#[path = "direction.rs"]
mod direction;
#[path = "keyboard.rs"]
mod keyboard;
#[path = "pending.rs"]
mod pending;
#[path = "sharing.rs"]
mod sharing;
#[path = "startup.rs"]
pub(crate) mod startup;

use centeral_sdk::Client;
use centeral_sdk::protocol::Event;
use centeral_sdk::protocol::GroupRecord;
use centeralsync_core::{
    AvailableSet, SyncEngine, SyncMode, SyncReport, SyncSet, can_share_new_space,
};
use futures::{SinkExt, StreamExt};
use iced::advanced::widget::operation::Operation;
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::theme::Palette;
use iced::widget::{
    button, container, scrollable, text, text_input,
};
use iced::{
    Border, Color, Element, Length, Rectangle, Shadow, Size, Subscription, Task, Theme, Vector,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SystemAppearance {
    dark: bool,
    accent: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormOperation {
    Choosing(u64),
    Saving(u64),
}

// Focus ownership only; the existing busy gate still serializes the work.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingControl {
    Refresh,
    Remove(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountConfirmation {
    set: SyncSet,
    account_id: String,
}

struct BackgroundDiscovery {
    ticket: u64,
    abort: iced::task::Handle,
}

#[derive(Debug, Default, PartialEq)]
struct ActionErrorScroll {
    content_height: f32,
    viewport_height: f32,
    y: f32,
}

impl ActionErrorScroll {
    fn can_scroll(&self, down: bool) -> bool {
        let extent = (self.content_height - self.viewport_height).max(0.0);
        let y = self.y.clamp(0.0, extent);
        if down { y < extent } else { y > 0.0 }
    }
}

#[path = "native_completed.rs"]
mod native_completed;

pub struct State {
    native_completed: native_completed::Owners,
    direction: direction::DirectionUi,
    sharing: sharing::Sharing,
    pending_setup: pending::PendingUi,
    account_id: Option<String>,
    draft_account_id: Option<String>,
    draft_available_groups: Vec<GroupRecord>,
    draft_path: Option<PathBuf>,
    account_review: Option<AccountConfirmation>,
    confirming_account: Option<u64>,
    sets: Vec<SyncSet>,
    groups: Vec<GroupRecord>,
    available: Vec<AvailableSet>,
    selected: Option<String>,
    creating: bool,
    add_cancel_epoch: u64,
    form_generation: u64,
    form_operation: Option<FormOperation>,
    pending_attach: Option<AvailableSet>,
    draft_name: String,
    draft_mode: SyncMode,
    draft_groups: BTreeSet<String>,
    busy: bool,
    // Background sync/discovery keeps configuration serialized, while draft navigation remains safe.
    syncing: bool,
    auto_sync: AutoSyncSchedule,
    background_discovery_sequence: u64,
    background_discovery: Option<BackgroundDiscovery>,
    // A manual sync owns this exact account/space pair, independently of selection or display names.
    single_sync_target: Option<(String, String)>,
    // One serialized operation owns this label; navigation cannot retarget its result.
    operation_label: Option<String>,
    pending_control: Option<PendingControl>,
    online: bool,
    // Direct discovery owns this status; saves and syncs keep their own progress.
    discovering: bool,
    notice: Option<String>,
    // Foreground failures survive unrelated background status updates until acknowledged.
    action_error: Option<String>,
    action_error_generation: u64,
    action_error_scroll: ActionErrorScroll,
    form_error: Option<String>,
    system_dark: bool,
    accent: Color,
    width: f32,
}

#[derive(Clone, Debug)]
pub enum Message {
    Direction(direction::DirectionMessage),
    DraftMode(u64, SyncMode),
    Sharing(sharing::SharingMessage),
    Pending(pending::PendingMessage),
    ConfiguredChecked(u64, Result<SyncOutcome, String>, pending::PendingLoad),
    AccountConfirmedChecked(u64, Result<Loaded, String>, pending::PendingLoad),
    Loaded(Result<Loaded, String>),
    Discovered(u64, Result<Loaded, String>),
    Select(String),
    Add,
    CancelAdd,
    MoveFocus(bool),
    PageSidebar(bool),
    PageConfirmation(bool),
    DraftName(String),
    ToggleGroup(String, bool),
    ChooseFolder,
    RetrySave,
    ReviewAccount(AccountConfirmation),
    ConfirmAccount(AccountConfirmation),
    AccountConfirmed(u64, Result<Loaded, String>),
    Attach(AvailableSet),
    FolderChosen(u64, Option<PathBuf>),
    Configured(u64, Result<SyncOutcome, String>),
    Sync(String),
    SyncAll,
    Synced(Result<SyncOutcome, String>),
    AutoSynced((u64, u64), Result<AutoSyncOutcome, String>),
    Remove(SyncSet),
    Removed(Result<Loaded, String>),
    Refresh,
    Tick,
    SystemAppearance(SystemAppearance),
    Resized(f32),
    OpenFolder(PathBuf),
    FolderOpened(PathBuf, Result<(), String>),
    DismissActionError(String, u64),
    ScrollActionError(String, bool, u64),
    ActionErrorContentResized(Size),
    ActionErrorViewportResized(Size),
    ActionErrorScrolled(String, f32, u64),
}

#[derive(Clone, Debug)]
pub struct Loaded {
    pending: pending::PendingLoad,
    account_id: Option<String>,
    sets: Vec<SyncSet>,
    groups: Vec<GroupRecord>,
    available: Vec<AvailableSet>,
    online: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SyncOutcome {
    loaded: Loaded,
    report: SyncReport,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct SyncScope {
    account_id: Option<String>,
    sets: Vec<SyncSet>,
}

impl SyncScope {
    fn new(account_id: Option<&str>, sets: &[SyncSet]) -> Self {
        Self {
            account_id: account_id.map(str::to_owned),
            sets: sets
                .iter()
                .map(|set| SyncSet {
                    id: set.id.clone(),
                    name: set.name.clone(),
                    local_root: set.local_root.clone(),
                    account_id: set.account_id.clone(),
                    group_ids: set.group_ids.clone(),
                    enabled: set.enabled,
                    mode: set.mode,
                    resource_creation_pending: set.resource_creation_pending,
                    last_sync_ms: None,
                    preserved_copies: Vec::new(),
                })
                .collect(),
        }
    }

    fn matches(&self, account_id: Option<&str>, sets: &[SyncSet]) -> bool {
        self.account_id.as_deref() == account_id
            && self.sets.len() == sets.len()
            && self.sets.iter().zip(sets).all(|(before, after)| {
                before.id == after.id
                    && before.name == after.name
                    && before.local_root == after.local_root
                    && before.account_id == after.account_id
                    && before.group_ids == after.group_ids
                    && before.enabled == after.enabled
                    && before.mode == after.mode
            })
    }
}

struct AutoSyncSchedule {
    generation: u64,
    sequence: u64,
    active: Option<(u64, u64)>,
    due: Instant,
    quiet_delay: Duration,
    pending: bool,
}

impl AutoSyncSchedule {
    fn new(now: Instant) -> Self {
        Self {
            generation: 0,
            sequence: 0,
            active: None,
            due: now,
            quiet_delay: Duration::from_secs(5),
            pending: false,
        }
    }

    fn reset(&mut self, now: Instant) {
        self.generation = self.generation.wrapping_add(1);
        self.due = now;
        self.quiet_delay = Duration::from_secs(5);
        self.pending = false;
        // An invalidated generation still owns its task until that task returns.
    }

    fn hint(&mut self, now: Instant) {
        self.due = now;
        self.quiet_delay = Duration::from_secs(5);
        self.pending = true;
    }

    fn begin(&mut self) -> (u64, u64) {
        self.sequence = self.sequence.wrapping_add(1);
        let ticket = (self.generation, self.sequence);
        self.active = Some(ticket);
        self.pending = false;
        ticket
    }

    fn completed(&mut self, quiet: bool, now: Instant) {
        self.active = None;
        self.quiet_delay = if quiet && !self.pending {
            (self.quiet_delay * 2).min(Duration::from_secs(60))
        } else {
            Duration::from_secs(5)
        };
        self.due = if self.pending {
            now
        } else {
            now + self.quiet_delay
        };
    }
}

#[derive(Clone, Debug)]
pub struct AutoSyncOutcome {
    outcome: SyncOutcome,
    quiet: bool,
}

fn quiet_full_sync(scope: &SyncScope, completed: usize, outcome: &SyncOutcome) -> bool {
    let eligible = scope
        .sets
        .iter()
        .filter(|set| can_sync(set, scope.account_id.as_deref()))
        .count();
    eligible > 0
        && completed == eligible
        && scope.matches(outcome.loaded.account_id.as_deref(), &outcome.loaded.sets)
        && outcome.loaded.online
        && outcome.error.is_none()
        && outcome.loaded.error.is_none()
        && outcome.report.changed() == 0
        && outcome.report.conflicts == 0
        && outcome.report.preserved_local.is_empty()
}

fn keyboard_target(action: Option<&Message>) -> String {
    match action {
        Some(Message::Select(id) | Message::Sync(id)) => id.clone(),
        Some(Message::Remove(set)) => set.id.clone(),
        Some(Message::Attach(available)) => format!("{}:{}", available.account_id, available.id),
        _ => String::new(),
    }
}

fn open_folder_control_id(set: &SyncSet) -> String {
    // A retained press belongs to both this space and its exact folder. Encoded
    // OS bytes keep distinct non-Unicode paths distinct without a lossy display.
    format!(
        "centeralsync-control-6:{:?}:{:?}",
        set.id,
        set.local_root.as_os_str().as_encoded_bytes()
    )
}

fn remove_control_id(set: &SyncSet) -> String {
    format!(
        "centeralsync-control-5:{:?}",
        (
            &set.account_id,
            &set.id,
            set.local_root.as_os_str().as_encoded_bytes(),
            &set.name,
            &set.group_ids,
            set.enabled,
            set.mode,
        )
    )
}

fn retain_remove_focus(state: &State, set: &SyncSet) -> bool {
    match &state.pending_control {
        Some(PendingControl::Remove(origin)) => {
            state.busy
                && !state.syncing
                && !state.creating
                && state.account_review.is_none()
                && state.form_operation.is_none()
                && state.confirming_account.is_none()
                && state.selected.as_deref() == Some(set.id.as_str())
                && origin == &remove_control_id(set)
        }
        Some(PendingControl::Refresh) => false,
        None => state.syncing,
    }
}

// Keep already-emitted page operations bound to the displayed account, space,
// and exact OS folder bytes, including paths that are not valid Unicode.
fn folder_detail_scroll_id(set: &SyncSet) -> String {
    format!(
        "sync-folder-details:{:?}:{:?}:{:?}",
        set.account_id,
        set.id,
        set.local_root.as_os_str().as_encoded_bytes()
    )
}

// Cancel removes the focused form subtree. Return to its still-valid origin,
// or an enabled control that remains useful while a background read completes.
fn cancel_focus_target(state: &State) -> Option<String> {
    if !state.creating && state.account_review.is_none() {
        return None;
    }
    if !state.busy {
        if let Some(review) = &state.account_review
            && review_is_current(state, review)
            && state.selected.as_deref() == Some(review.set.id.as_str())
        {
            return Some(format!(
                "sync-review-account:{}:{}",
                review.set.id, review.account_id
            ));
        }
        if let Some(available) = &state.pending_attach
            && state.account_id.as_deref() == Some(available.account_id.as_str())
            && state
                .available
                .iter()
                .any(|row| row.account_id == available.account_id && row.id == available.id)
        {
            return Some(format!(
                "centeralsync-control-3:{}:{}",
                available.account_id, available.id
            ));
        }
    }
    if !state.busy || state.syncing {
        Some("centeralsync-control-1:".into())
    } else {
        selected_set(state).map(open_folder_control_id)
    }
}

fn focus_selected_folder(state: &State) -> Task<Message> {
    // Completion must not take focus from a different form that is still open.
    if state.creating
        || state.account_review.is_some()
        || sharing::active(state)
        || pending::active(state)
        || direction::active(state)
    {
        return Task::none();
    }
    keyboard::focus(
        selected_set(state)
            .map(open_folder_control_id)
            .unwrap_or_else(|| "centeralsync-control-1:".into()),
    )
}

pub fn boot() -> (State, Task<Message>) {
    (
        State {
            native_completed: native_completed::Owners::default(),
            direction: direction::DirectionUi::default(),
            sharing: sharing::Sharing::default(),
            pending_setup: pending::PendingUi::default(),
            account_id: None,
            draft_account_id: None,
            draft_available_groups: Vec::new(),
            draft_path: None,
            account_review: None,
            confirming_account: None,
            sets: Vec::new(),
            groups: Vec::new(),
            available: Vec::new(),
            selected: None,
            creating: false,
            add_cancel_epoch: 0,
            form_generation: 0,
            form_operation: None,
            pending_attach: None,
            draft_name: String::new(),
            draft_mode: SyncMode::SendReceive,
            draft_groups: BTreeSet::new(),
            busy: true,
            syncing: false,
            auto_sync: AutoSyncSchedule::new(Instant::now()),
            background_discovery_sequence: 0,
            background_discovery: None,
            single_sync_target: None,
            operation_label: None,
            pending_control: None,
            online: false,
            discovering: true,
            notice: None,
            action_error: None,
            action_error_generation: 0,
            action_error_scroll: ActionErrorScroll::default(),
            form_error: None,
            system_dark: true,
            accent: Theme::Dark.palette().primary,
            width: 1180.0,
        },
        Task::perform(load(), Message::Loaded),
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    update_at(state, message, Instant::now())
}

fn update_at(state: &mut State, message: Message, now: Instant) -> Task<Message> {
    // A queued completion from a revoked poll owns neither UI state nor scheduling.
    if let Message::Discovered(ticket, _) = &message
        && state.background_discovery.as_ref().map(|poll| poll.ticket) != Some(*ticket)
    {
        return Task::none();
    }
    let reconciles_scope = matches!(
        &message,
        Message::Loaded(_)
            | Message::Pending(pending::PendingMessage::Completed(_, _))
            | Message::Direction(direction::DirectionMessage::Completed(_, _))
            | Message::Discovered(_, _)
            | Message::Synced(_)
            | Message::AutoSynced(_, _)
            | Message::Configured(_, _)
            | Message::ConfiguredChecked(_, _, _)
            | Message::AccountConfirmedChecked(_, _, _)
            | Message::AccountConfirmed(_, _)
            | Message::Removed(_)
    );
    let before = reconciles_scope.then(|| SyncScope::new(state.account_id.as_deref(), &state.sets));
    let task = update_inner(state, message, now);
    if before.is_some_and(|scope| !scope.matches(state.account_id.as_deref(), &state.sets)) {
        state.auto_sync.reset(now);
    }
    // A busy-time full/manual or remote hint survives completion, but never
    // crosses account/configuration changes or creates concurrent work.
    if state.auto_sync.pending
        && !state.busy
        && state.account_review.is_none()
        && !sharing::active(state)
        && !pending::active(state)
        && !direction::active(state)
    {
        return Task::batch([task, update_inner(state, Message::Tick, now)]);
    }
    task
}

fn background_discovery_can_yield(state: &State) -> bool {
    state.background_discovery.is_some()
        && state.busy
        && state.syncing
        && state.discovering
        && state.form_operation.is_none()
        && state.confirming_account.is_none()
}

fn local_folder_actions_available(state: &State) -> bool {
    !state.busy || background_discovery_can_yield(state)
}

fn start_background_discovery(
    state: &mut State,
    task: Task<Result<Loaded, String>>,
) -> Task<Message> {
    state.background_discovery_sequence = state.background_discovery_sequence.wrapping_add(1);
    let ticket = state.background_discovery_sequence;
    let (task, abort) = task
        .map(move |result| Message::Discovered(ticket, result))
        .abortable();
    state.background_discovery = Some(BackgroundDiscovery {
        ticket,
        abort: abort.abort_on_drop(),
    });
    state.busy = true;
    state.syncing = true;
    state.discovering = true;
    state.single_sync_target = None;
    state.operation_label = None;
    state.auto_sync.pending = false;
    task
}

fn update_inner(state: &mut State, message: Message, now: Instant) -> Task<Message> {
    if direction::active(state) && !direction::accepts(&message) {
        return Task::none();
    }
    if sharing::active(state) && !sharing::accepts(&message) {
        return Task::none();
    }
    if pending::active(state) && !pending::accepts(&message) {
        return Task::none();
    }
    let admits_local_work = match &message {
        Message::Add => true,
        Message::ChooseFolder => state.creating,
        Message::RetrySave => state.creating && state.draft_path.is_some(),
        _ => false,
    };
    if admits_local_work && background_discovery_can_yield(state) {
        // Revoke ownership before aborting; already-queued results must be inert.
        let poll = state.background_discovery.take().expect("owned discovery");
        poll.abort.abort();
        state.busy = false;
        state.syncing = false;
        state.discovering = false;
    }
    if state.busy
        && matches!(
            &message,
            Message::ChooseFolder
                | Message::RetrySave
                | Message::ReviewAccount(_)
                | Message::ConfirmAccount(_)
                | Message::Attach(_)
                | Message::Sync(_)
                | Message::Remove(_)
                | Message::Refresh
        )
    {
        return Task::none();
    }
    if state.form_operation.is_some()
        && matches!(
            &message,
            Message::Select(_)
                | Message::CancelAdd
                | Message::DraftName(_)
                | Message::DraftMode(_, _)
                | Message::ToggleGroup(_, _)
        )
    {
        return Task::none();
    }
    if state.confirming_account.is_some()
        && matches!(
            &message,
            Message::Select(_) | Message::Add | Message::CancelAdd
        )
    {
        return Task::none();
    }
    // Only loaded-list results can move a retained sidebar control. Avoid
    // collecting keys on draft edits or scheduling a reveal on unchanged polls.
    let previous_sidebar_keys = matches!(
        &message,
        Message::Loaded(Ok(_))
            | Message::Discovered(_, Ok(_))
            | Message::Synced(Ok(_))
            | Message::Configured(_, Ok(_))
            | Message::AccountConfirmed(_, Ok(_))
            | Message::Removed(Ok(_))
    )
    .then(|| sidebar_row_keys(state));
    match message {
        Message::Direction(message) => {
            let mutation = matches!(&message, direction::DirectionMessage::Confirm(_));
            let was_busy = state.busy;
            let task = direction::update(state, message);
            if mutation && !was_busy && state.busy {
                state.native_completed.invalidate(None);
            }
            return task;
        }
        Message::DraftMode(generation, mode) => {
            if generation == state.form_generation
                && state.creating
                && state.form_operation.is_none()
                && (state.pending_attach.is_some() || mode != SyncMode::ReceiveOnly)
            {
                state.draft_mode = mode;
            }
        }
        Message::Sharing(message) => return sharing::update(state, message),
        Message::Pending(message) => return pending::update(state, message),
        Message::ConfiguredChecked(generation, result, pending) => {
            if state.form_operation != Some(FormOperation::Saving(generation)) {
                return Task::none();
            }
            let task = update_inner(state, Message::Configured(generation, result), now);
            pending::observe(state, pending);
            return task;
        }
        Message::AccountConfirmedChecked(generation, result, pending) => {
            if state.confirming_account != Some(generation) {
                return Task::none();
            }
            let task = update_inner(state, Message::AccountConfirmed(generation, result), now);
            pending::observe(state, pending);
            return task;
        }
        Message::Loaded(result) => {
            state.discovering = false;
            state.pending_control = None;
            state.busy = false;
            state.operation_label = None;
            match result {
                Ok(loaded) => apply_loaded(state, loaded),
                Err(error) => {
                    pending::observe(state, Err(error.clone()));
                    state.notice = Some(error);
                }
            }
        }
        Message::Discovered(_, result) => {
            state.background_discovery = None;
            state.discovering = false;
            state.syncing = false;
            // A matching poll still releases its status if local work owns busy.
            if state.form_operation.is_some() || state.confirming_account.is_some() {
                return Task::none();
            }
            state.busy = false;
            state.single_sync_target = None;
            match result {
                Ok(loaded) => apply_loaded(state, loaded),
                Err(error) => state.notice = Some(error),
            }
        }
        Message::Select(id) => {
            state.account_review = None;
            state.selected = Some(id);
            state.creating = false;
            state.form_generation = state.form_generation.wrapping_add(1);
        }
        Message::Add => {
            if state.busy && !state.syncing {
                return Task::none();
            }
            if state.creating {
                return keyboard::focus("sync-name");
            }
            state.creating = true;
            state.form_generation = state.form_generation.wrapping_add(1);
            state.pending_attach = None;
            state.account_review = None;
            state.draft_account_id = state.account_id.clone();
            state.draft_available_groups = state.groups.clone();
            state.draft_path = None;
            state.draft_name.clear();
            state.draft_mode = SyncMode::SendReceive;
            state.draft_groups.clear();
            state.form_error = None;
            return keyboard::focus("sync-name");
        }
        Message::CancelAdd => {
            if direction::active(state) {
                return direction::cancel_current(state);
            }
            if sharing::active(state) {
                return sharing::cancel_current(state);
            }
            if pending::active(state) {
                return pending::update(state, pending::PendingMessage::Close);
            }
            let target = cancel_focus_target(state);
            if state.account_review.take().is_some() {
                state.form_generation = state.form_generation.wrapping_add(1);
                return target.map_or_else(Task::none, keyboard::focus);
            }
            if !state.creating {
                return Task::none();
            }
            if state.pending_attach.is_none() {
                state.add_cancel_epoch = state.add_cancel_epoch.wrapping_add(1);
            }
            state.creating = false;
            state.form_generation = state.form_generation.wrapping_add(1);
            state.pending_attach = None;
            state.form_error = None;
            return target.map_or_else(Task::none, keyboard::focus);
        }
        Message::MoveFocus(backwards) => {
            return keyboard::focus_cycle(None, backwards);
        }
        Message::PageSidebar(down) => {
            return keyboard::scroll_page("sync-sidebar-scroll", down);
        }
        Message::PageConfirmation(down) => {
            let id = if direction::active(state) {
                "sync-direction-details".to_string()
            } else if sharing::active(state) {
                "sync-sharing-details".to_string()
            } else if pending::active(state) {
                "sync-pending-details".to_string()
            } else if state.account_review.is_some() {
                "sync-account-details".to_string()
            } else if state.creating {
                format!("sync-create-fields:{}", state.form_generation)
            } else if let Some(set) = selected_set(state) {
                folder_detail_scroll_id(set)
            } else {
                "sync-empty-details".to_string()
            };
            return keyboard::scroll_page(id, down);
        }
        Message::DraftName(name) => state.draft_name = name,
        Message::ToggleGroup(id, selected) => {
            if selected {
                if state.pending_attach.is_some()
                    || state
                        .draft_available_groups
                        .iter()
                        .any(|group| group.id == id && can_choose_group(state, group))
                {
                    state.draft_groups.insert(id);
                }
            } else {
                state.draft_groups.remove(&id);
            }
        }
        Message::ReviewAccount(review) => {
            if state.creating || !review_is_current(state, &review) {
                return Task::none();
            }
            state.form_generation = state.form_generation.wrapping_add(1);
            state.account_review = Some(review);
            state.notice = None;
            return keyboard::focus("sync-account-cancel");
        }
        Message::ConfirmAccount(review) => {
            if state.account_review.as_ref() != Some(&review) || !review_is_current(state, &review)
            {
                state.notice = Some("The account or saved folder changed. Cancel and review the current folder again.".into());
                return Task::none();
            }
            state.busy = true;
            state.form_generation = state.form_generation.wrapping_add(1);
            let generation = state.form_generation;
            state.confirming_account = Some(generation);
            state.auto_sync.reset(now);
            return Task::perform(
                pending::after(confirm_account(review)),
                move |(result, pending)| {
                    Message::AccountConfirmedChecked(generation, result, pending)
                },
            );
        }
        Message::AccountConfirmed(generation, result) => {
            if state.confirming_account != Some(generation) {
                return Task::none();
            }
            state.confirming_account = None;
            state.busy = false;
            match result {
                Ok(loaded) => {
                    apply_loaded(state, loaded);
                    state.account_review = None;
                    let confirmed = "Account confirmed. Enabled folders can now sync automatically with this account.";
                    state.notice = Some(match state.notice.take() {
                        Some(error) => format!("{confirmed} Refresh failed: {error}"),
                        None => confirmed.into(),
                    });
                    return focus_selected_folder(state);
                }
                Err(error) => {
                    // Persistence can fail after a change became visible. Keep
                    // the error and require fresh authority without claiming success.
                    state.account_id = None;
                    state.groups.clear();
                    state.available.clear();
                    state.online = false;
                    state.notice = Some(format!("{error}. Refresh to reload before syncing."));
                }
            }
        }
        Message::RetrySave => {
            if !state.creating {
                return Task::none();
            }
            let Some(path) = state.draft_path.clone() else {
                return Task::none();
            };
            state.busy = true;
            state.form_error = None;
            state.form_generation = state.form_generation.wrapping_add(1);
            let generation = state.form_generation;
            state.form_operation = Some(FormOperation::Choosing(generation));
            return update(state, Message::FolderChosen(generation, Some(path)));
        }
        Message::ChooseFolder => {
            if !state.creating {
                return Task::none();
            }
            state.busy = true;
            state.operation_label = None;
            state.form_error = None;
            state.form_generation = state.form_generation.wrapping_add(1);
            let generation = state.form_generation;
            state.form_operation = Some(FormOperation::Choosing(generation));
            return Task::perform(pick_folder(), move |path| {
                Message::FolderChosen(generation, path)
            });
        }
        Message::Attach(available) => {
            if state.account_id.as_deref() != Some(available.account_id.as_str()) {
                state.notice = Some(
                    "The account changed. Refresh the available spaces before attaching.".into(),
                );
                return Task::none();
            }
            state.account_review = None;
            state.draft_account_id = Some(available.account_id.clone());
            state.draft_available_groups = state.groups.clone();
            state.draft_path = None;
            state.busy = true;
            state.operation_label = None;
            state.pending_attach = Some(available.clone());
            state.draft_name = available.name;
            state.draft_mode = SyncMode::SendReceive;
            state.draft_groups.clear();
            state.creating = true;
            state.form_error = None;
            state.form_generation = state.form_generation.wrapping_add(1);
            state.busy = false;
            state.form_operation = None;
            // Choose direction before any picker completion can start attachment sync.
            return keyboard::focus("sync-name");
        }
        Message::FolderChosen(generation, path) => {
            if state.form_operation != Some(FormOperation::Choosing(generation)) {
                return Task::none();
            }
            if state.form_generation != generation || !state.creating {
                state.busy = false;
                state.operation_label = None;
                state.form_operation = None;
                return Task::none();
            }
            let Some(path) = path else {
                state.busy = false;
                state.operation_label = None;
                state.form_operation = None;
                return restore_name_after_chooser_cancel(generation);
            };
            state.draft_path = Some(path.clone());
            if state.pending_attach.is_none()
                && let Some(error) = pending::creation_block(state, &path)
            {
                state.busy = false;
                state.form_operation = None;
                state.operation_label = None;
                state.form_error = Some(error);
                return keyboard::focus("sync-name");
            }
            state.form_operation = Some(FormOperation::Saving(generation));
            state.auto_sync.reset(now);
            let name = state.draft_name.clone();
            state.operation_label = Some(if name.trim().is_empty() {
                path.display().to_string()
            } else {
                format!("{} ({})", name.trim(), path.display())
            });
            let groups = state.draft_groups.iter().cloned().collect();
            let attach = state.pending_attach.clone();
            let account_id = state.draft_account_id.clone();
            let mode = state.draft_mode;
            return Task::perform(
                pending::after(create_or_attach(
                    path,
                    name,
                    groups,
                    attach,
                    account_id,
                    mode,
                    state.native_completed.clone(),
                )),
                move |(result, pending)| Message::ConfiguredChecked(generation, result, pending),
            );
        }
        Message::Sync(id) => {
            if !state
                .sets
                .iter()
                .any(|set| set.id == id && can_sync(set, state.account_id.as_deref()))
            {
                state.notice = Some("This folder cannot sync in the current account. Review its saved account below.".into());
                return Task::none();
            }
            state.operation_label = state
                .sets
                .iter()
                .find(|set| set.id == id)
                .map(|set| format!("{} ({})", set.name, set.local_root.display()));
            state.busy = true;
            state.syncing = true;
            state.single_sync_target = state
                .account_id
                .clone()
                .map(|account| (account, id.clone()));
            state.auto_sync.reset(now);
            return Task::perform(
                sync_one(id, state.native_completed.clone()),
                Message::Synced,
            );
        }
        Message::SyncAll => {
            state.auto_sync.hint(now);
            return update_inner(state, Message::Tick, now);
        }
        Message::Tick => {
            if state.busy || state.account_review.is_some() || now < state.auto_sync.due {
                return Task::none();
            }
            if !has_sync_targets(state) {
                // Local drafts defer discovery without consuming queued sync hints.
                if state.creating {
                    return Task::none();
                }
                // Discovery stays on the normal tick; it is not a completed scan.
                return start_background_discovery(state, Task::future(load()));
            }
            state.busy = true;
            state.syncing = true;
            state.single_sync_target = None;
            state.operation_label = None;
            state.auto_sync.pending = false;
            let scope = SyncScope::new(state.account_id.as_deref(), &state.sets);
            let ticket = state.auto_sync.begin();
            return Task::perform(
                sync_all(scope, state.native_completed.clone()),
                move |result| Message::AutoSynced(ticket, result),
            );
        }
        Message::AutoSynced(ticket, result) => {
            if state.auto_sync.active != Some(ticket) || state.form_operation.is_some() {
                return Task::none();
            }
            if ticket.0 != state.auto_sync.generation {
                state.busy = false;
                state.syncing = false;
                state.single_sync_target = None;
                state.operation_label = None;
                state.auto_sync.completed(false, now);
                return Task::none();
            }
            let quiet = result.as_ref().is_ok_and(|outcome| outcome.quiet);
            let task = update_inner(
                state,
                Message::Synced(result.map(|outcome| outcome.outcome)),
                now,
            );
            state.auto_sync.completed(quiet, now);
            return task;
        }
        Message::Synced(result) => {
            // A background result never owns the current form or its validation error.
            if state.form_operation.is_some() {
                return Task::none();
            }
            state.busy = false;
            state.syncing = false;
            state.single_sync_target = None;
            let label = state.operation_label.take();
            state.auto_sync.active = None;
            apply_sync_result(state, result, label.as_deref());
        }
        Message::Configured(generation, result) => {
            if state.form_operation != Some(FormOperation::Saving(generation)) {
                return Task::none();
            }
            state.busy = false;
            state.form_operation = None;
            let owns_form = state.creating && state.form_generation == generation;
            let saved = result.is_ok();
            let label = state.operation_label.take();
            let error = result.as_ref().err().cloned();
            // The visible form already identifies its Name and chosen folder.
            // Lead with the reason instead of repeating an unbounded draft label.
            let result_label = if owns_form && !saved {
                None
            } else {
                label.as_deref()
            };
            apply_sync_result(state, result, result_label);
            if owns_form {
                state.form_error = error;
                if saved {
                    state.creating = false;
                    state.pending_attach = None;
                    // apply_loaded preserves a surviving selection; focus that
                    // actual folder, without guessing the saved target's ID.
                    return focus_selected_folder(state);
                } else {
                    return keyboard::focus("sync-name");
                }
            }
        }
        Message::Remove(expected) => {
            let mut rows = state.sets.iter().filter(|set| set.id == expected.id);
            if state.creating
                || state.account_review.is_some()
                || state.selected.as_deref() != Some(expected.id.as_str())
                || !rows
                    .next()
                    .is_some_and(|row| row.same_attachment_configuration(&expected))
                || rows.next().is_some()
            {
                return Task::none();
            }
            state.native_completed.invalidate(None);
            state.pending_control = Some(PendingControl::Remove(remove_control_id(&expected)));
            state.operation_label = Some(format!(
                "{} ({})",
                expected.name,
                expected.local_root.display()
            ));
            state.busy = true;
            state.auto_sync.reset(now);
            return Task::perform(remove(expected), Message::Removed);
        }
        Message::Removed(result) => {
            state.pending_control = None;
            state.busy = false;
            let label = state.operation_label.take();
            match result {
                Ok(loaded) => {
                    let previous = selected_set(state).map(open_folder_control_id);
                    apply_loaded(state, loaded);
                    if previous != selected_set(state).map(open_folder_control_id) {
                        return focus_selected_folder(state);
                    }
                }
                Err(error) => {
                    // Removal may have saved the config before metadata cleanup
                    // failed. Preserve the error and rows without stale sync authority.
                    state.account_id = None;
                    state.groups.clear();
                    state.available.clear();
                    state.online = false;
                    let error = format!("{error}. Refresh to reload before syncing.");
                    return set_action_error(
                        state,
                        match label {
                            Some(label) => format!("{label}: {error}"),
                            None => error,
                        },
                    );
                }
            }
        }
        Message::Refresh => {
            state.discovering = true;
            state.pending_control = Some(PendingControl::Refresh);
            state.auto_sync.reset(now);
            state.busy = true;
            state.operation_label = None;
            return Task::perform(load(), Message::Loaded);
        }
        Message::SystemAppearance(appearance) => {
            state.system_dark = appearance.dark;
            state.accent = appearance.accent;
        }
        Message::Resized(width) => {
            state.width = width;
            return keyboard::reveal_focused(None);
        }
        Message::OpenFolder(path) => {
            return Task::perform(open_folder(path.clone()), move |result| {
                Message::FolderOpened(path, result)
            });
        }
        Message::FolderOpened(path, Err(error)) => {
            return set_action_error(state, format!("{}: {error}", path.display()));
        }
        Message::FolderOpened(_, Ok(())) => {}
        Message::ScrollActionError(expected, down, generation) => {
            if state.action_error.as_deref() == Some(expected.as_str())
                && state.action_error_generation == generation
                && state.action_error_scroll.can_scroll(down)
            {
                return iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_by(
                        action_error_scroll_id(generation).into(),
                        scrollable::AbsoluteOffset {
                            x: 0.0,
                            y: if down { 48.0 } else { -48.0 },
                        },
                    ),
                );
            }
        }
        Message::DismissActionError(expected, generation) => {
            if state.action_error.as_deref() == Some(expected.as_str())
                && state.action_error_generation == generation
            {
                state.action_error = None;
                state.action_error_scroll = ActionErrorScroll::default();
                return keyboard::focus_cycle(None, false);
            }
        }
        Message::ActionErrorContentResized(size) => {
            let was_overflowing = state.action_error_scroll.can_scroll(false)
                || state.action_error_scroll.can_scroll(true);
            state.action_error_scroll.content_height = size.height;
            if was_overflowing {
                return focus_collapsed_error_pager(state);
            }
        }
        Message::ActionErrorViewportResized(size) => {
            let was_overflowing = state.action_error_scroll.can_scroll(false)
                || state.action_error_scroll.can_scroll(true);
            state.action_error_scroll.viewport_height = size.height;
            if was_overflowing {
                return focus_collapsed_error_pager(state);
            }
        }
        Message::ActionErrorScrolled(expected, y, generation) => {
            if state.action_error.as_deref() == Some(expected.as_str())
                && state.action_error_generation == generation
            {
                state.action_error_scroll.y = y;
            }
        }
    }
    if previous_sidebar_keys.is_some_and(|keys| keys != sidebar_row_keys(state)) {
        // Resolve Current after rebuilding the tree. A user who moved focus to
        // the detail pane while discovery completed must keep that focus.
        return keyboard::reveal_focused(Some("sync-sidebar".into()));
    }
    Task::none()
}

fn apply_sync_result(state: &mut State, result: Result<SyncOutcome, String>, label: Option<&str>) {
    match result {
        Ok(outcome) => {
            let changed = outcome.report.changed();
            let conflicts = outcome.report.conflicts;
            let preserved = outcome.report.preserved_local;
            let failure = outcome
                .error
                .clone()
                .or_else(|| outcome.loaded.error.clone());
            apply_loaded(state, outcome.loaded);
            state.notice = failure.or_else(|| {
                let change_label = if changed == 1 { "change" } else { "changes" };
                Some(if conflicts > 0 {
                    format!("Synced {changed} {change_label} · resolved {conflicts} conflicts")
                } else if changed > 0 {
                    format!("Synced {changed} {change_label}")
                } else {
                    "No changes needed on this device".into()
                })
            });
            if !preserved.is_empty() {
                let status = state.notice.take().unwrap_or_default();
                let copy_label = if preserved.len() == 1 {
                    "copy"
                } else {
                    "copies"
                };
                state.notice = Some(format!(
                    "{status} · kept {} prior {copy_label} for review. Open folder and show hidden files: {}",
                    preserved.len(),
                    preserved.join(", ")
                ));
            }
        }
        Err(error) => {
            // A local failure does not confirm that Centeral is reachable.
            if error.contains("not running") || error.contains("signed in") {
                state.online = false;
            }
            state.notice = Some(error);
        }
    }
    // Classify the raw error first: a folder name is not connectivity evidence.
    if let (Some(label), Some(notice)) = (label, state.notice.as_mut()) {
        *notice = format!("{label}: {notice}");
    }
}

fn apply_loaded(state: &mut State, loaded: Loaded) {
    state
        .native_completed
        .reconcile(loaded.account_id.as_deref(), Some(&loaded.sets));
    pending::observe(state, loaded.pending);
    state.account_id = loaded.account_id;
    state.online = loaded.online;
    state.groups = loaded.groups;
    state.available = loaded.available;
    state.sets = loaded.sets;
    state.notice = loaded.error;
    if state
        .selected
        .as_ref()
        .is_none_or(|id| !state.sets.iter().any(|set| &set.id == id))
    {
        state.selected = state.sets.first().map(|set| set.id.clone());
    }
}

fn can_sync(set: &SyncSet, account_id: Option<&str>) -> bool {
    set.enabled && account_id.is_some() && set.account_id.as_deref() == account_id
}

fn sync_action_label(state: &State, set: &SyncSet) -> &'static str {
    if !state.syncing {
        "Sync"
    } else if !has_sync_targets(state) {
        "Checking Centeral…"
    } else if !can_sync(set, state.account_id.as_deref()) {
        "Sync paused"
    } else if state
        .single_sync_target
        .as_ref()
        .is_none_or(|(account, id)| set.account_id.as_ref() == Some(account) && &set.id == id)
    {
        "Syncing…"
    } else {
        "Sync"
    }
}

fn has_sync_targets(state: &State) -> bool {
    state
        .sets
        .iter()
        .any(|set| can_sync(set, state.account_id.as_deref()))
}

fn review_is_current(state: &State, review: &AccountConfirmation) -> bool {
    review.set.account_id.is_none()
        && state.account_id.as_deref() == Some(review.account_id.as_str())
        && state.sets.iter().any(|set| set == &review.set)
}

fn draft_identity(state: &State) -> String {
    match &state.draft_account_id {
        Some(account) => format!("Account: {account}\nThis draft stays with this account. If Centeral changes account, saving will fail without adopting the new account."),
        None => "Account not confirmed. This folder will be saved locally and will not sync until you explicitly confirm an account.".into(),
    }
}

fn confirmation_control_id(review: &AccountConfirmation) -> String {
    // Bind a retained press to the entire displayed row and the explicit account.
    format!(
        "sync-account-confirm:{:?}:{:?}",
        review.set, review.account_id
    )
}

fn account_review_view<'a>(state: &'a State, review: &'a AccountConfirmation) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::{desktop_shell, setup::Command};
    let current = review_is_current(state, review);
    desktop_shell::account(desktop_shell::Account {
        title: "Confirm account for this folder",
        warning: "This folder has no saved account. Confirm only if this account owns the intended sync space. Confirmation enables ordinary automatic sync for an enabled folder. Files may be uploaded, downloaded or removed during that sync.",
        folder: format!("Folder: {}", review.set.local_root.display()),
        space: format!("Space: {}\nSpace ID: {}", review.set.name, review.set.id),
        account: format!("Account: {}", review.account_id),
        stale: if current { "" } else { "The account or saved folder changed. Cancel and review the current folder again." },
        notice: state.notice.as_deref().unwrap_or_default(), scroll: "sync-account-details".into(),
        cancel: Command {
            id: "sync-account-cancel".into(), caption: "Cancel".into(),
            message: state.confirming_account.is_none().then_some(Message::CancelAdd),
        },
        confirm: Command {
            id: confirmation_control_id(review).into(),
            caption: (if state.confirming_account.is_some() { "Confirming…" } else { "Confirm this account" }).into(),
            message: (!state.busy && current).then(|| Message::ConfirmAccount(review.clone())),
        },
    }, primary_button_style, raised_surface, |id, msg, b| keyboard::keyboard_control(id, msg, b))
}

async fn confirm_account(review: AccountConfirmation) -> Result<Loaded, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    engine
        .confirm_account(&review.set, &review.account_id)
        .await
        .map_err(|error| error.to_string())?;
    let saved_sets = engine.sets().to_vec();
    Ok(loaded_after_reload(
        saved_sets,
        load().await,
        "Saved folders could not be reloaded after account confirmation",
    )
    .0)
}

/// Ends the retained session; an active worker still follows its original
/// cancellation/closure path. Disconnect is not a claimed filesystem join.
pub fn retire_native_execution(state: &mut State) {
    state.native_completed.retire();
}

pub fn defer_sharing_close(state: &mut State, window: iced::window::Id) -> bool {
    sharing::defer_close(state, window)
}

pub fn take_completed_sharing_close(state: &mut State) -> Option<iced::window::Id> {
    sharing::take_completed_close(state)
}

pub fn defer_pending_close(state: &mut State, window: iced::window::Id) -> bool {
    pending::defer_close(state, window)
}

pub fn take_completed_pending_close(state: &mut State) -> Option<iced::window::Id> {
    pending::take_completed_close(state)
}

pub fn defer_direction_close(state: &mut State, window: iced::window::Id) -> bool {
    direction::defer_close(state, window)
}

pub fn take_completed_direction_close(state: &mut State) -> Option<iced::window::Id> {
    direction::take_completed_close(state)
}

const MAIN_VIEW_PADDING: f32 = 20.0;
const COMPACT_WINDOW_WIDTH: f32 = 850.0;

fn main_header<'a>(
    state: &'a State, current_theme: &Theme, available_width: f32,
) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::{desktop_shell, setup::Command};
    let (status, requested) = if state.discovering {
        ("Checking Centeral…", current_theme.extended_palette().background.weak.text)
    } else if state.online {
        ("Centeral ready", state.accent)
    } else {
        ("Centeral offline", current_theme.palette().danger)
    };
    let add = (!state.busy || state.syncing).then_some(Message::Add);
    let h = desktop_shell::Header {
        logo: logo(state.accent), name: centeralsync_core::APP_DISPLAY_NAME,
        status, color: readable_neutral_text(current_theme, requested),
        refresh: Command {
            id: "sync-refresh".into(),
            caption: (if state.discovering { "Checking…" } else { "Refresh" }).into(),
            message: (!state.busy).then_some(Message::Refresh),
        },
        sync: Command {
            id: format!("centeralsync-control-0:{:?}", state.account_id).into(),
            caption: "Sync now".into(),
            message: (!state.busy && state.account_review.is_none() && has_sync_targets(state)).then_some(Message::SyncAll),
        },
        add: Command {
            id: format!("centeralsync-control-1:{}", keyboard_target(add.as_ref())).into(),
            caption: "Add folder".into(), message: add,
        },
        keep_refresh_focus: state.syncing || (state.busy && state.pending_control == Some(PendingControl::Refresh)),
        keep_sync_focus: state.syncing,
    };
    desktop_shell::header(h, available_width < COMPACT_WINDOW_WIDTH - 2.0 * MAIN_VIEW_PADDING,
        floating_bar, if state.online { primary_button_style } else { button::secondary },
        |id, msg, retain, b| keyboard::keyboard_control_with_temporary_disable(id, msg, retain, b))
}

fn main_body<'a>(
    state: &'a State,
    current_theme: &Theme,
    available_width: f32,
) -> Element<'a, Message> {
    let compact = available_width < COMPACT_WINDOW_WIDTH - 2.0 * MAIN_VIEW_PADDING;
    let detail = if let Some(review) = &state.account_review {
        account_review_view(state, review)
    } else if state.creating {
        create_view(state, current_theme)
    } else if let Some(set) = selected_set(state) {
        detail_view(state, set, current_theme, compact)
    } else {
        empty_view(state, current_theme)
    };
    let has_rows = !state.sets.is_empty() || !state.available.is_empty();
    let show_list = has_rows && !(compact && (state.creating || state.account_review.is_some()));
    let body = smallthingz_sync_choice_review::browse::panes(
        compact,
        show_list.then(|| sidebar(state, current_theme, compact)),
        detail,
    );

    Element::new(BrowseViewportMemory {
        phase: if state.account_review.is_some()
            || (state.creating && state.pending_attach.is_some())
        {
            BrowsePhase::Other
        } else if state.creating {
            BrowsePhase::Add
        } else {
            BrowsePhase::Browse
        },
        origin: BrowseOrigin {
            account_id: state.account_id.clone(),
            detail_id: selected_set(state).map(folder_detail_scroll_id),
        },
        cancel_epoch: state.add_cancel_epoch,
        sidebar_present: !state.sets.is_empty() || !state.available.is_empty(),
        content: body,
    })
}

pub fn view(state: &State) -> Element<'_, Message> {
    if direction::active(state) {
        return direction::view(state);
    }
    if sharing::active(state) {
        return sharing::view(state);
    }
    if pending::active(state) {
        return pending::view(state);
    }
    let current_theme = theme(state);
    let header_theme = current_theme.clone();
    let header = iced::widget::responsive(move |size| main_header(state, &header_theme, size.width))
        .height(Length::Shrink);
    let body = iced::widget::responsive(move |size| main_body(state, &current_theme, size.width))
        .height(Length::Fill);
    keyboard::navigation(None, smallthingz_sync_choice_review::desktop_shell::frame(
        header.into(), pending::banner_command(state), body.into(), foreground_error_view(state),
        MAIN_VIEW_PADDING, canvas,
        |id, msg, b| keyboard::keyboard_control_with_temporary_disable(id, msg, state.syncing, b),
    ))
}

// Only the two browsing viewports survive an abandoned Add form. Widget trees,
// focus, presses and drafts still follow the ordinary active-view lifecycle.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BrowseOrigin {
    account_id: Option<String>,
    detail_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowsePhase {
    Browse,
    Add,
    Other,
}

#[derive(Clone, Copy, Default)]
struct BrowseOffsets {
    sidebar: Option<f32>,
    detail: Option<f32>,
}

#[derive(Clone)]
struct BrowseBookmark {
    origin: BrowseOrigin,
    offsets: BrowseOffsets,
    cancel_epoch: u64,
}

struct BrowseViewportState {
    phase: BrowsePhase,
    measured_origin: Option<BrowseOrigin>,
    offsets: BrowseOffsets,
    bookmark: Option<BrowseBookmark>,
    restore: Option<BrowseBookmark>,
    restore_applied: bool,
}

struct BrowseViewportMemory<'a> {
    phase: BrowsePhase,
    origin: BrowseOrigin,
    cancel_epoch: u64,
    sidebar_present: bool,
    content: Element<'a, Message>,
}

struct BrowseScrollOperation<'a> {
    detail_id: Option<&'a str>,
    offsets: BrowseOffsets,
    restore: bool,
    found: BrowseOffsets,
    skip_scroll_contents: bool,
}

impl Operation for BrowseScrollOperation<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if !std::mem::take(&mut self.skip_scroll_contents) {
            visit(self);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&iced::advanced::widget::Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        // The two panes are siblings; their rows and text need no traversal.
        self.skip_scroll_contents = true;
        let (wanted, found) = if id == Some(&"sync-sidebar-scroll".into()) {
            (self.offsets.sidebar, &mut self.found.sidebar)
        } else if self
            .detail_id
            .is_some_and(|detail| id == Some(&detail.to_owned().into()))
        {
            (self.offsets.detail, &mut self.found.detail)
        } else {
            return;
        };
        let extent = (content_bounds.height - bounds.height).max(0.0);
        *found = Some(translation.y.clamp(0.0, extent));
        if self.restore
            && let Some(y) = wanted
        {
            // Store the clamped value, not an oversized latent offset that
            // could jump later if the content grows.
            state.scroll_to(scrollable::AbsoluteOffset {
                x: None,
                y: Some(y.clamp(0.0, extent)),
            });
        }
    }
}

impl BrowseViewportMemory<'_> {
    fn measure(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &iced::Renderer) {
        if self.phase != BrowsePhase::Browse {
            return;
        }
        let mut operation = BrowseScrollOperation {
            detail_id: self.origin.detail_id.as_deref(),
            offsets: BrowseOffsets::default(),
            restore: false,
            found: BrowseOffsets::default(),
            skip_scroll_contents: false,
        };
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut operation,
        );
        let state = tree.state.downcast_mut::<BrowseViewportState>();
        state.measured_origin = Some(self.origin.clone());
        state.offsets = operation.found;
    }

    fn settle_restore(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<BrowseViewportState>();
        if state.restore_applied {
            state.restore = None;
            state.restore_applied = false;
        }
    }
}

impl Widget<Message, Theme, iced::Renderer> for BrowseViewportMemory<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<BrowseViewportState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(BrowseViewportState {
            phase: self.phase,
            measured_origin: None,
            offsets: BrowseOffsets::default(),
            bookmark: None,
            restore: None,
            restore_applied: false,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<BrowseViewportState>();
        if state.phase == BrowsePhase::Browse && self.phase == BrowsePhase::Add {
            state.bookmark =
                (state.measured_origin.as_ref() == Some(&self.origin)).then(|| BrowseBookmark {
                    origin: self.origin.clone(),
                    offsets: state.offsets,
                    cancel_epoch: self.cancel_epoch,
                });
            state.restore = None;
        } else if state.phase == BrowsePhase::Add && self.phase == BrowsePhase::Browse {
            state.restore = state.bookmark.take().filter(|saved| {
                saved.origin == self.origin && saved.cancel_epoch != self.cancel_epoch
            });
        } else if self.phase != BrowsePhase::Add {
            state.bookmark = None;
        }
        if self.phase == BrowsePhase::Other
            || state
                .bookmark
                .as_ref()
                .is_some_and(|saved| saved.origin != self.origin)
        {
            state.bookmark = None;
        }
        if self.phase != BrowsePhase::Browse
            || state
                .restore
                .as_ref()
                .is_some_and(|saved| saved.origin != self.origin)
        {
            state.restore = None;
        }
        if !self.sidebar_present
            && let Some(saved) = &mut state.restore
        {
            // A genuinely empty return has no sidebar to restore. Do not
            // carry this offset into a later, newly populated discovery.
            saved.offsets.sidebar = None;
        }
        state.restore_applied = false;
        state.phase = self.phase;
        tree.diff_children(&[&self.content]);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let saved = tree
            .state
            .downcast_ref::<BrowseViewportState>()
            .restore
            .clone();
        if let Some(saved) = saved {
            let mut operation = BrowseScrollOperation {
                detail_id: saved.origin.detail_id.as_deref(),
                offsets: saved.offsets,
                restore: true,
                found: BrowseOffsets::default(),
                skip_scroll_contents: false,
            };
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut operation,
            );
            // Layout can measure more than once. Keep the frozen values until
            // the first real event/operation after both target panes are found.
            tree.state
                .downcast_mut::<BrowseViewportState>()
                .restore_applied = (saved.offsets.sidebar.is_none()
                || operation.found.sidebar.is_some())
                && (saved.offsets.detail.is_none() || operation.found.detail.is_some());
        }
        self.measure(tree, Layout::new(&node), renderer);
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        self.settle_restore(tree);
        self.measure(tree, layout, renderer);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        self.settle_restore(tree);
        self.measure(tree, layout, renderer);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

// Reconcile the whole sidebar sequence, including section markers. Iced 0.14's
// keyed Column can append on a middle insertion, then diff existing rows by
// position. Move whole Trees by identity first and leave every other behavior
// (layout, events, scrolling, operations and overlays) to an ordinary Column.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SidebarRowKey {
    SpacesHeading,
    AvailableGap,
    AvailableHeading,
    Saved(Option<String>, String),
    Available(String, String),
}

fn sidebar_row_keys(state: &State) -> Vec<SidebarRowKey> {
    let mut keys = Vec::with_capacity(state.sets.len() + state.available.len() + 3);
    keys.push(SidebarRowKey::SpacesHeading);
    keys.extend(
        state
            .sets
            .iter()
            .map(|set| SidebarRowKey::Saved(set.account_id.clone(), set.id.clone())),
    );
    if !state.available.is_empty() {
        keys.extend([SidebarRowKey::AvailableGap, SidebarRowKey::AvailableHeading]);
        keys.extend(
            state
                .available
                .iter()
                .map(|set| SidebarRowKey::Available(set.account_id.clone(), set.id.clone())),
        );
    }
    keys
}

struct SidebarRows<'a> {
    keys: Vec<SidebarRowKey>,
    content: Element<'a, Message>,
}

struct SidebarRowsState {
    keys: Vec<SidebarRowKey>,
    unique: bool,
}

impl Widget<Message, Theme, iced::Renderer> for SidebarRows<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SidebarRowsState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SidebarRowsState {
            keys: self.keys.clone(),
            unique: self.keys.iter().collect::<BTreeSet<_>>().len() == self.keys.len(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<SidebarRowsState>();
        let column = &mut tree.children[0];
        if state.keys != self.keys || !state.unique {
            let mut counts = BTreeMap::new();
            for key in &self.keys {
                *counts.entry(key).or_insert(0_usize) += 1;
            }
            let mut retained = BTreeMap::new();
            if state.keys.len() == column.children.len() {
                for (key, child) in std::mem::take(&mut state.keys)
                    .into_iter()
                    .zip(std::mem::take(&mut column.children))
                {
                    // Duplicate identities are ambiguous. Neither occurrence
                    // may donate focus or a retained press to a later row.
                    match retained.entry(key) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(Some(child));
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            entry.insert(None);
                        }
                    }
                }
            }
            column.children = self
                .keys
                .iter()
                .map(|key| {
                    if counts[key] == 1 {
                        retained.remove(key).flatten().unwrap_or_else(Tree::empty)
                    } else {
                        Tree::empty()
                    }
                })
                .collect();
            state.keys = self.keys.clone();
            state.unique = counts.len() == self.keys.len();
        }
        column.diff(&self.content);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // Leave page keys available to the detail pane when the sidebar fits.
        if !shell.is_event_captured()
            && let Some(down) = page_direction(event)
            && layout.bounds().height > viewport.height
        {
            struct SidebarFocus(bool);

            impl Operation for SidebarFocus {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    if !self.0 {
                        visit(self);
                    }
                }

                fn focusable(
                    &mut self,
                    _: Option<&iced::advanced::widget::Id>,
                    _: Rectangle,
                    state: &mut dyn iced::advanced::widget::operation::Focusable,
                ) {
                    self.0 |= state.is_focused();
                }
            }

            let mut focus = SidebarFocus(false);
            self.operate(tree, layout, renderer, &mut focus);
            if focus.0 {
                shell.publish(Message::PageSidebar(down));
                shell.capture_event();
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

fn sidebar<'a>(state: &'a State, current_theme: &Theme, compact: bool) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::browse::list;

    let palette = current_theme.extended_palette();
    let styles = list::Styles {
        muted: muted_color(state, current_theme, palette.background.base.color),
        selected_muted: muted_color(state, current_theme, palette.background.strong.color),
        accent: state.accent,
        monogram,
        saved: nav_button,
        available: button::text,
    };
    let saved = state.sets.iter().map(|set| {
        let action = (state.form_operation.is_none() && state.confirming_account.is_none())
            .then(|| Message::Select(set.id.clone()));
        list::Saved {
            labels: list::Labels {
                name: &set.name,
                account: format!("Account: {}", set.account_id.as_deref().unwrap_or("not confirmed")).into(),
                identity: format!("Space ID: {}", set.id).into(),
            },
            initial: set.name.chars().next().unwrap_or('S'),
            path: short_path(&set.local_root).into(),
            indicator: if set.enabled { "↕" } else { "—" },
            selected: state.selected.as_deref() == Some(&set.id) && !state.creating,
            command: list::Command {
                id: format!("centeralsync-control-2:{}", keyboard_target(action.as_ref())).into(),
                action,
                retain_focus: false,
            },
        }
    });
    let available = state.available.iter().map(|set| list::Available {
        labels: list::Labels {
            name: &set.name,
            account: format!("Account: {}", set.account_id).into(),
            identity: format!("Space ID: {}", set.id).into(),
        },
        glyph: "＋",
        caption: "Attach",
        command: list::Command {
            id: format!("centeralsync-control-3:{}:{}", set.account_id, set.id).into(),
            action: (!state.busy && state.account_id.as_deref() == Some(set.account_id.as_str()))
                .then(|| Message::Attach(set.clone())),
            retain_focus: state.syncing,
        },
    });
    let content = list::rows(
        list::Headings { saved: "SYNC SPACES", available: "AVAILABLE" },
        styles,
        saved,
        available,
        keyboard::keyboard_control_with_temporary_disable,
    );
    let rows = Element::new(SidebarRows {
        keys: sidebar_row_keys(state),
        content,
    });
    list::viewport("sync-sidebar".into(), "sync-sidebar-scroll".into(), compact, rows)
}

fn detail_view<'a>(
    state: &'a State,
    set: &'a SyncSet,
    current_theme: &Theme,
    compact: bool,
) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::browse::detail;

    let palette = current_theme.extended_palette();
    let styles = detail::Styles {
        accent: state.accent,
        muted: muted_color(state, current_theme, palette.background.weak.color),
        notice_muted: muted_color(state, current_theme, palette.background.strong.color),
        icon: accent_well,
        notice: soft_surface,
        surface: raised_surface,
    };
    let groups = set
        .group_ids
        .iter()
        .filter_map(|id| {
            state
                .groups
                .iter()
                .find(|group| &group.id == id && set.account_id == state.account_id)
        })
        .map(|group| group.name.as_str())
        .collect::<Vec<_>>();
    let group_selection = if set.group_ids.is_empty() {
        "None".into()
    } else if groups.len() != set.group_ids.len() {
        format!("{} selected groups", set.group_ids.len())
    } else {
        groups.join(", ")
    };
    let last_sync = set
        .last_sync_ms
        .map(relative_time)
        .unwrap_or_else(|| "Not synced yet".into());
    let account = match (&set.account_id, &state.account_id) {
        (Some(saved), Some(current)) if saved == current => format!("Account: {saved}").into(),
        (Some(saved), Some(current)) => format!("Saved account: {saved}\nCurrent account: {current}\nSync is paused. Switch Centeral back to the saved account.").into(),
        (Some(saved), None) => format!("Saved account: {saved}\nSync is paused until this account is available in Centeral.").into(),
        (None, _) => "Account not confirmed. This folder will not sync automatically. Review the folder and account before enabling sync.".into(),
    };
    let account_action = match (&set.account_id, &state.account_id) {
        (None, Some(account_id)) => {
            let action = (!state.busy).then_some(());
            let button = detail::action("Review account…", action, button::secondary);
            detail::AccountAction::Review(keyboard::keyboard_control(
                format!("sync-review-account:{}:{}", set.id, account_id),
                action,
                button,
            ).map(move |()| Message::ReviewAccount(AccountConfirmation {
                set: set.clone(), account_id: account_id.clone(),
            })))
        }
        (None, None) => detail::AccountAction::Prompt(
            "Connect Centeral, then refresh to review an account.",
        ),
        _ => detail::AccountAction::None,
    };
    let sync = {
        let label = sync_action_label(state, set);
        let action = (!state.busy && can_sync(set, state.account_id.as_deref()))
            .then(|| Message::Sync(set.id.clone()));
        let discovering = state.discovering;
        let button = detail::action(label, action.clone(), move |theme, status| {
            sync_button_style(theme, status, label, discovering)
        });
        keyboard::keyboard_control_with_temporary_disable(
            format!("centeralsync-control-4:{}:{:?}", set.id, set.account_id),
            action,
            state.syncing,
            button,
        )
    };
    let open = {
        let action = Some(Message::OpenFolder(set.local_root.clone()));
        let button = detail::action("Open folder", action.clone(), button::secondary);
        keyboard::keyboard_control(open_folder_control_id(set), action, button)
    };
    let path = set.local_root.display().to_string();
    let remove = {
        let action = (!state.busy).then_some(());
        keyboard::keyboard_control_with_temporary_disable(
            remove_control_id(set),
            action,
            retain_remove_focus(state, set),
            detail::remove_button(
                format!("Remove “{}” from this device", set.name),
                path.clone(),
                action,
                button::danger,
            ),
        )
        .map(move |()| Message::Remove(set.clone()))
    };
    let notice = state.notice.as_deref().map(|notice| {
        if state.syncing && !state.discovering {
            format!("Previous status: {notice}").into()
        } else {
            notice.into()
        }
    });
    let preserved = if set.preserved_copies.is_empty() {
        "".into()
    } else {
        let copy_label = if set.preserved_copies.len() == 1 { "copy" } else { "copies" };
        format!("{} prior {copy_label} recorded for review. Show hidden files in this folder to inspect .centeralsync-preserved-* directories.", set.preserved_copies.len()).into()
    };

    detail::view(
        detail::Labels {
            glyph: "↕",
            title: &set.name,
            path,
            identity: format!("Space ID: {}", set.id),
            account,
            metrics: [
                ("GROUPS SELECTED HERE", group_selection),
                ("LAST SYNC", last_sync),
                ("MODE", set.mode.to_string()),
            ],
            notice,
            preserved,
            guidance: "Downloads are verified before replacing your files. Linked devices are included when syncing; existing Centeral group shares remain active.",
        },
        detail::Parts {
            sync,
            account_action,
            direction: direction::entry(state, set),
            sharing: sharing::choices(state, set),
            open,
            remove,
        },
        styles,
        iced::advanced::widget::Id::from(folder_detail_scroll_id(set)),
        compact,
    )
}

fn can_choose_group(state: &State, group: &GroupRecord) -> bool {
    state.pending_attach.is_some()
        || state
            .draft_account_id
            .as_deref()
            .is_some_and(|account| can_share_new_space(group, account))
}

fn create_view<'a>(state: &'a State, current_theme: &Theme) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::{
        create_form::{self, Actions, Fields, Group, Styles},
        setup::Command,
    };

    let accent = readable_neutral_text(current_theme, state.accent);
    let idle = state.form_operation.is_none();
    let local = local_folder_actions_available(state);
    let submit = if state.draft_path.is_some() { Message::RetrySave } else { Message::ChooseFolder };
    let name = text_input("Name (optional)", &state.draft_name)
        .id("sync-name")
        .style(name_input_style)
        .on_input_maybe(idle.then_some(Message::DraftName))
        .on_submit_maybe(local.then_some(submit))
        .padding(12);
    let name = Element::new(ChooserNameInput {
        generation: state.form_generation,
        value: &state.draft_name,
        content: name.into(),
    });

    let fields = Fields {
        title: if state.pending_attach.is_some() { "Attach sync space" } else { "New sync space" },
        scroll: format!("sync-create-fields:{}", state.form_generation).into(),
        name: ("Name (optional)", if idle { name } else { keyboard::disabled(name) }),
        error: state.form_error.as_deref().map(|msg| (msg, readable_neutral_text(current_theme, current_theme.palette().danger))),
        group_title: "ADD GROUP SHARES",
        group_explanation: "Save your group choices, then review sharing on the folder page. Saving does not grant access; existing group shares stay active.",
        device: ("Your linked devices", "Always", accent),
        direction: direction::draft_choices(state),
        notice: state.notice.as_deref().map(|msg| ("SYNC STATUS", msg)),
        attachment: state.pending_attach.as_ref().map(|set| (
            format!("Space ID: {}", set.id).into(),
            readable_neutral_text(current_theme, current_theme.extended_palette().background.weak.text),
        )),
        identity: draft_identity(state).into(),
        path: state.draft_path.as_ref().map(|p| format!("Chosen folder: {}", p.display())).unwrap_or_default().into(),
    };
    let choices = state.draft_available_groups.iter().map(|group| {
        let selected = state.draft_groups.contains(&group.id);
        let can_choose = can_choose_group(state, group);
        Group {
            id: format!("share-group:{}", group.id).into(),
            caption: format!("{}\nGroup ID: {}", group.name, group.id).into(),
            selected,
            toggle: (idle && (selected || can_choose)).then_some(move |value| Message::ToggleGroup(group.id.clone(), value)),
            hint: (!can_choose).then_some(("Sharing a new sync space requires group admin access.", accent)),
        }
    });
    let cancel = idle.then_some(Message::CancelAdd);
    let choose = local.then_some(Message::ChooseFolder);
    let actions = Actions {
        cancel: Command {
            id: format!("centeralsync-control-7:{}", keyboard_target(cancel.as_ref())).into(),
            caption: "Cancel".into(), message: cancel,
        },
        choose: Command {
            id: format!("centeralsync-control-8:{}", keyboard_target(choose.as_ref())).into(),
            caption: match state.form_operation {
                Some(FormOperation::Choosing(_)) => "Choosing folder…",
                Some(FormOperation::Saving(_)) if state.draft_account_id.is_some() => "Saving and syncing…",
                Some(FormOperation::Saving(_)) => "Saving folder…",
                None => "Choose folder…",
            }.into(),
            message: choose,
        },
        retain_choose_focus: state.syncing,
        retry: state.draft_path.as_ref().map(|_| Command {
            id: "sync-retry-save".into(),
            caption: "Retry saving chosen folder".into(),
            message: local.then_some(Message::RetrySave),
        }),
    };
    create_form::form(fields, choices, actions, Styles {
        primary: primary_button_style, surface: raised_surface, notice: soft_surface,
    }, |id, msg, retain, content| keyboard::keyboard_control_with_temporary_disable(id, msg, retain, content))
}

// Only the matching chooser-cancel operation opts into cursor-preserving focus.
// Ordinary focus, cursor movement and selection operations retain Iced semantics.
struct NameCursorRestore(bool);

fn restore_name_after_chooser_cancel(generation: u64) -> Task<Message> {
    use iced::advanced::widget::Id;
    use iced::advanced::widget::operation::{self, Focusable, Outcome, Scrollable};

    struct Restore {
        target: Id,
        scroll_id: Id,
        restored: bool,
    }

    struct Reveal {
        scroll_id: Id,
        frame: Option<(Rectangle, Rectangle, Vector)>,
        name: Option<Rectangle>,
    }

    impl Operation for Reveal {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            content: Rectangle,
            translation: Vector,
            _: &mut dyn Scrollable,
        ) {
            if id == Some(&self.scroll_id) {
                self.frame = Some((bounds, content, translation));
            }
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
            if id == Some(&Id::new("sync-name")) {
                if state.is_focused() {
                    self.name = Some(bounds);
                }
            } else {
                state.unfocus();
            }
        }

        fn finish(&self) -> Outcome<()> {
            let (Some((viewport, content, translation)), Some(name)) = (self.frame, self.name)
            else {
                return Outcome::None;
            };
            // This Name has one start-anchored vertical form scrollable. Match
            // the shared focus helper's margin, oversized fallback and clamp.
            let margin = 4.0_f32.min(viewport.height / 4.0);
            let top = viewport.y + margin;
            let bottom = viewport.y + viewport.height - margin;
            let visible_y = name.y - translation.y;
            let delta = if name.height > bottom - top || visible_y < top {
                visible_y - top
            } else if visible_y + name.height > bottom {
                visible_y + name.height - bottom
            } else {
                0.0
            };
            let next = (translation.y + delta)
                .clamp(0.0, (content.height - viewport.height).max(0.0));
            if (next - translation.y).abs() <= f32::EPSILON {
                Outcome::None
            } else {
                Outcome::Chain(Box::new(operation::scrollable::scroll_to(
                    self.scroll_id.clone(),
                    scrollable::AbsoluteOffset { x: None, y: Some(next) },
                )))
            }
        }
    }

    impl Operation for Restore {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn custom(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if id == Some(&self.target)
                && let Some(request) = state.downcast_mut::<NameCursorRestore>()
            {
                request.0 = true;
                self.restored = true;
            }
        }

        fn finish(&self) -> Outcome<()> {
            if self.restored {
                // All follow-up passes finish inside this one widget action,
                // before the desktop loop's completion redraw. A disabled or
                // replaced Name cannot initiate cleanup or reveal.
                Outcome::Chain(Box::new(Reveal {
                    scroll_id: self.scroll_id.clone(),
                    frame: None,
                    name: None,
                }))
            } else {
                Outcome::None
            }
        }
    }

    iced::advanced::widget::operate(Restore {
        target: format!("sync-name-restore:{generation}").into(),
        scroll_id: format!("sync-create-fields:{generation}").into(),
        restored: false,
    })
    .discard()
}

// A transparent adapter keeps the stock TextInput tree, layout and input path.
// The ordinary Operation::TextInput trait has no cursor getter; use the stock
// concrete state only for the explicit cancellation request above.
struct ChooserNameInput<'a> {
    generation: u64,
    value: &'a str,
    content: Element<'a, Message>,
}

impl Widget<Message, Theme, iced::Renderer> for ChooserNameInput<'_> {
    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
        let mut request = NameCursorRestore(false);
        operation.custom(
            Some(&format!("sync-name-restore:{}", self.generation).into()),
            layout.bounds(),
            &mut request,
        );
        if request.0 {
            type InputState = text_input::State<
                <iced::Renderer as iced::advanced::text::Renderer>::Paragraph,
            >;
            let input = tree.state.downcast_mut::<InputState>();
            let cursor = input.cursor().state(&text_input::Value::new(self.value));
            input.focus();
            match cursor {
                text_input::cursor::State::Index(index) => input.move_cursor_to(index),
                text_input::cursor::State::Selection { start, end } => {
                    input.select_range(start, end);
                }
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            text: Some(text), ..
        }) = event
            && text.chars().nth(1).is_some()
            && !text.chars().any(char::is_control)
        {
            // A dead-key fallback can produce several characters at once.
            // Let the stock editor handle shortcuts before committing all text;
            // its ordinary KeyPressed path inserts only the first character.
            let mut key = event.clone();
            if let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { text, .. }) = &mut key {
                *text = None;
            }
            self.content.as_widget_mut().update(
                tree, &key, layout, cursor, renderer, clipboard, shell, viewport,
            );
            if !shell.is_event_captured() {
                let commit = iced::Event::InputMethod(
                    iced::advanced::input_method::Event::Commit(text.to_string()),
                );
                self.content.as_widget_mut().update(
                    tree, &commit, layout, cursor, renderer, clipboard, shell, viewport,
                );
            }
            return;
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, iced::Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}


fn action_error_scroll_id(generation: u64) -> String {
    format!("sync-action-error-text:{generation}")
}

fn set_action_error(state: &mut State, error: String) -> Task<Message> {
    // Identical retry text is still a new occurrence; queued callbacks own only
    // the failure that produced them.
    state.action_error_generation = state.action_error_generation.wrapping_add(1);
    state.action_error = Some(error);
    // Sensors publish only changed sizes, so retain geometry for equal-sized errors.
    state.action_error_scroll.y = 0.0;
    // Each accepted failure starts at its beginning, even an identical retry,
    // without moving the page or focus.
    Task::batch([
        iced::advanced::widget::operate(iced::advanced::widget::operation::scrollable::scroll_to(
            action_error_scroll_id(state.action_error_generation).into(),
            scrollable::AbsoluteOffset {
                x: None,
                y: Some(0.0),
            },
        )),
        // An identical replacement may inherit a hidden pager while its old
        // occurrence's measured-overflow handoff is still queued.
        focus_collapsed_error_pager(state),
    ])
}

fn focus_collapsed_error_pager(state: &State) -> Task<Message> {
    use iced::advanced::widget::Id;
    use iced::advanced::widget::operation::{self, Focusable, Operation, Outcome};

    let Some(error) = state.action_error.as_ref() else {
        return Task::none();
    };
    if state.action_error_scroll.can_scroll(false) || state.action_error_scroll.can_scroll(true) {
        return Task::none();
    }

    struct Handoff {
        scroll_id: Id,
        current_occurrence: bool,
        pagers: [Id; 2],
        dismiss: Id,
        owns_hidden_focus: bool,
    }

    impl Operation for Handoff {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            _: Rectangle,
            _: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            self.current_occurrence |= id == Some(&self.scroll_id);
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
            // Resolve ownership against the rebuilt tree. Another measurement
            // may have restored overflow or another error may have replaced it.
            if bounds.height == 0.0
                && state.is_focused()
                && id.is_some_and(|id| self.pagers.contains(id))
            {
                self.owns_hidden_focus = true;
            }
        }

        fn finish(&self) -> Outcome<()> {
            if self.current_occurrence && self.owns_hidden_focus {
                Outcome::Chain(Box::new(operation::focusable::focus(self.dismiss.clone())))
            } else {
                Outcome::None
            }
        }
    }

    iced::advanced::widget::operate(Handoff {
        scroll_id: action_error_scroll_id(state.action_error_generation).into(),
        current_occurrence: false,
        pagers: [
            format!("sync-error-up:{error}").into(),
            format!("sync-error-down:{error}").into(),
        ],
        dismiss: format!("sync-dismiss-error:{error}").into(),
        owns_hidden_focus: false,
    })
    .discard()
}

// Keep semantic keyboard focus while a newer failure cancels an older pointer press.
fn error_occurrence<'a>(
    generation: u64,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(ErrorOccurrence {
        generation,
        content: content.into(),
    })
}

struct ErrorOccurrence<'a> {
    generation: u64,
    content: Element<'a, Message>,
}

struct ErrorOccurrenceState(u64);

impl Widget<Message, Theme, iced::Renderer> for ErrorOccurrence<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ErrorOccurrenceState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(ErrorOccurrenceState(self.generation))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<ErrorOccurrenceState>();
        if state.0 != self.generation {
            state.0 = self.generation;
            tree.children[0] = Tree::new(&self.content);
        } else {
            tree.children[0].diff(&self.content);
        }
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

fn foreground_error_view(state: &State) -> Option<Element<'_, Message>> {
    use smallthingz_sync_choice_review::{desktop_shell::feedback, setup::Command};

    let error = state.action_error.as_ref()?;
    let generation = state.action_error_generation;
    let current_theme = theme(state);
    let pager = |down, id: String, caption: &'static str| Command {
        id: id.into(),
        caption: caption.into(),
        message: state.action_error_scroll.can_scroll(down)
            .then(|| Message::ScrollActionError(error.clone(), down, generation)),
    };
    Some(feedback::banner(
        feedback::Banner {
            text: format!("Previous action failed: {error}").into(),
            color: readable_neutral_text(&current_theme, current_theme.palette().danger),
            scroll: action_error_scroll_id(generation).into(),
            up: pager(false, format!("sync-error-up:{error}"), "Scroll up"),
            down: pager(true, format!("sync-error-down:{error}"), "Scroll down"),
            dismiss: Command {
                id: format!("sync-dismiss-error:{error}").into(),
                caption: "Dismiss error".into(),
                message: Some(Message::DismissActionError(error.clone(), generation)),
            },
            surface: soft_surface,
        },
        Message::ActionErrorContentResized,
        Message::ActionErrorViewportResized,
        move |y| Message::ActionErrorScrolled(error.clone(), y, generation),
        |id, action, pager, child| {
            let child = error_occurrence(generation, child);
            if pager {
                keyboard::keyboard_control_with_temporary_disable(id, action, true, child)
            } else {
                keyboard::keyboard_control(id, action, child)
            }
        },
    ))
}

fn empty_view<'a>(state: &'a State, current_theme: &Theme) -> Element<'a, Message> {
    use smallthingz_sync_choice_review::{browse, setup::Command};
    let (title, description, first, first_message, second, second_message) = if state.online {
        ("Choose what stays together", "Pick a folder, then share it with your devices or a group.",
         "Add a folder", Message::Add, "Check Centeral again", Message::Refresh)
    } else if state.discovering {
        ("Checking Centeral…", "Loading saved folders and checking for available sync spaces.",
         "Check Centeral again", Message::Refresh, "Choose a folder for later", Message::Add)
    } else {
        ("Connect to Centeral",
         "Open Centeral and sign in, then check again. You can choose a local folder now and sync it later.",
         "Check Centeral again", Message::Refresh, "Choose a folder for later", Message::Add)
    };
    let command = |id: &'static str, caption: &'static str, msg: Message| {
        let enabled = !state.busy
            || (matches!(&msg, Message::Add) && background_discovery_can_yield(state));
        Command { id: id.into(), caption: caption.into(), message: enabled.then_some(msg) }
    };
    browse::empty(browse::Empty {
        icon: "↕", title, description, notice: state.notice.as_deref().unwrap_or_default(),
        scroll: "sync-empty-details".into(), accent: state.accent,
        muted: muted_color(state, current_theme, current_theme.extended_palette().background.weak.color),
        primary: command(if state.online { "sync-empty-primary:add" } else { "sync-empty-primary:refresh" },
                         first, first_message),
        secondary: (!state.online || state.notice.is_some()).then(|| {
            command(if state.online { "sync-empty-secondary:refresh" } else { "sync-empty-secondary:add" },
                    second, second_message)
        }),
        primary_style: primary_button_style, surface: raised_surface,
    }, |id, message, content| keyboard::keyboard_control_with_temporary_disable(id, message, state.syncing, content))
}

fn selected_set(state: &State) -> Option<&SyncSet> {
    state
        .selected
        .as_ref()
        .and_then(|id| state.sets.iter().find(|set| &set.id == id))
}

fn logo(accent: Color) -> Element<'static, Message> {
    container(text("↕").size(18).color(accent))
        .width(30)
        .height(30)
        .center_x(30)
        .center_y(30)
        .style(accent_well)
        .into()
}

fn short_path(path: &std::path::Path) -> String {
    let value = path.display().to_string();
    if value.chars().count() > 28 {
        format!(
            "…{}",
            value
                .chars()
                .rev()
                .take(27)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        )
    } else {
        value
    }
}

fn relative_time(timestamp_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seconds = now.saturating_sub(timestamp_ms) / 1_000;
    match seconds {
        0..=10 => "Just now".into(),
        11..=59 => format!("{seconds}s ago"),
        60..=3_599 => format!("{}m ago", seconds / 60),
        _ => format!("{}h ago", seconds / 3_600),
    }
}

fn primary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    if status != button::Status::Disabled
        && let Some(iced::Background::Color(background)) = style.background
        && quantized_text_contrast(style.text_color, background) < 4.6
    {
        // Keep the system accent and the actual active/hovered fill unchanged.
        // Opaque black or white always reaches at least sqrt(21), about 4.58:1;
        // some middle-luminance fills cannot reach 4.6 with foreground alone.
        style.text_color = if quantized_text_contrast(Color::BLACK, background)
            > quantized_text_contrast(Color::WHITE, background)
        {
            Color::BLACK
        } else {
            Color::WHITE
        };
    }
    style
}

fn sync_button_style(
    theme: &Theme,
    status: button::Status,
    label: &str,
    discovering: bool,
) -> button::Style {
    let mut style = primary_button_style(theme, status);
    if status == button::Status::Disabled
        && label == "Syncing…"
        && !discovering
        && let Some(iced::Background::Color(fill)) = style.background
    {
        // The hero sits on raised_surface. Make this disabled fill opaque so
        // progress text has a known background on every renderer.
        let surface = theme.extended_palette().background.weak.color;
        let background = Color::from_rgb(
            fill.r * fill.a + surface.r * (1.0 - fill.a),
            fill.g * fill.a + surface.g * (1.0 - fill.a),
            fill.b * fill.a + surface.b * (1.0 - fill.a),
        );
        style.background = Some(background.into());
        style.text_color = if quantized_text_contrast(Color::BLACK, background)
            > quantized_text_contrast(Color::WHITE, background)
        {
            Color::BLACK
        } else {
            Color::WHITE
        };
    }
    style
}

fn quantized_text_contrast(foreground: Color, background: Color) -> f32 {
    // Test the colors that the opaque primary button will produce in 8-bit RGB.
    let pixel = |color: Color| {
        Color::from_rgb8(
            (color.r * 255.0).round() as u8,
            (color.g * 255.0).round() as u8,
            (color.b * 255.0).round() as u8,
        )
    };
    pixel(foreground).relative_contrast(pixel(background))
}

fn readable_neutral_text(theme: &Theme, color: Color) -> Color {
    // Strong is the darkest current neutral surface in light mode and the
    // lightest in dark mode. Readability here also covers base and weak.
    readable_text(
        theme.extended_palette().background.strong.color,
        color,
        theme.palette().text,
    )
}

fn readable_text(background: Color, requested: Color, fallback: Color) -> Color {
    // Keep a readable system accent; otherwise retain its hue while moving
    // toward the theme text. The small margin tolerates 8-bit pixel rounding.
    if requested.relative_contrast(background) >= 4.6 {
        return requested;
    }
    for step in 1..=20 {
        let candidate = iced::theme::palette::mix(requested, fallback, step as f32 / 20.0);
        if candidate.relative_contrast(background) >= 4.6 {
            return candidate;
        }
    }
    fallback
}

fn name_input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    if status != text_input::Status::Disabled
        && let iced::Background::Color(background) = style.background
    {
        style.placeholder = readable_text(background, style.placeholder, theme.palette().text);
        let palette = theme.extended_palette();
        if matches!(status, text_input::Status::Focused { .. })
            && [background, palette.background.weak.color]
                .into_iter()
                .any(|surface| quantized_text_contrast(style.border.color, surface) < 3.0)
        {
            // Keep a visible focus cue when the system accent blends into either surface.
            style.border.color = palette.background.base.text;
            style.border.width = 2.0;
        }
    }
    style
}

fn muted_color(state: &State, theme: &Theme, background: Color) -> Color {
    let requested = if state.system_dark {
        Color::from_rgb8(157, 165, 174)
    } else {
        Color::from_rgb8(83, 91, 99)
    };
    // Muted labels appear on base, raised, and selected/notice surfaces.
    // Preserve their existing tone wherever that actual surface is readable.
    readable_text(background, requested, theme.palette().text)
}

fn canvas(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.extended_palette().background.base.color.into()),
        text_color: Some(theme.palette().text),
        ..Default::default()
    }
}

fn floating_bar(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.weak.color.into()),
        text_color: Some(theme.palette().text),
        border: Border {
            radius: 12.into(),
            ..Default::default()
        },
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(if theme.palette().background.r < 0.5 {
                0.34
            } else {
                0.12
            }),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}

fn raised_surface(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.weak.color.into()),
        text_color: Some(theme.palette().text),
        border: Border {
            radius: 14.into(),
            ..Default::default()
        },
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(if theme.palette().background.r < 0.5 {
                0.30
            } else {
                0.10
            }),
            offset: Vector::new(0.0, 7.0),
            blur_radius: 24.0,
        },
        ..Default::default()
    }
}

fn soft_surface(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.extended_palette().background.strong.color.into()),
        border: Border {
            radius: 8.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn accent_well(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.palette().primary.scale_alpha(0.12).into()),
        border: Border {
            radius: 12.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn monogram(theme: &Theme, selected: bool) -> container::Style {
    container::Style {
        background: Some(if selected {
            theme.palette().primary.scale_alpha(0.16).into()
        } else {
            theme.extended_palette().background.strong.color.into()
        }),
        text_color: Some(if selected {
            theme.palette().primary
        } else {
            theme.palette().text
        }),
        border: Border {
            radius: 9.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn nav_button(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let mut style = button::text(theme, status);
    if selected {
        style.background = Some(theme.extended_palette().background.strong.color.into());
        style.text_color = theme.palette().text;
        style.border.radius = 10.into();
    }
    style
}

pub fn theme(state: &State) -> Theme {
    let base = if state.system_dark {
        Theme::Dark.palette()
    } else {
        Theme::Light.palette()
    };
    Theme::custom(
        if state.system_dark {
            "System Dark"
        } else {
            "System Light"
        },
        Palette {
            primary: state.accent,
            ..base
        },
    )
}

pub fn subscription(_state: &State) -> Subscription<Message> {
    Subscription::batch([
        iced::time::every(Duration::from_secs(5)).map(|_| Message::Tick),
        Subscription::run(system_preference_stream),
        Subscription::run(provider_event_stream),
        iced::event::listen_with(key_event),
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
    ])
}

fn page_direction(event: &iced::Event) -> Option<bool> {
    use iced::keyboard::{Event, Key, key::Named};

    match event {
        iced::Event::Keyboard(Event::KeyPressed {
            key: Key::Named(key),
            modifiers,
            ..
        }) if modifiers.is_empty() => match key {
            Named::PageUp => Some(false),
            Named::PageDown => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn key_event(
    event: iced::Event,
    status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    if status == iced::event::Status::Ignored
        && let Some(down) = page_direction(&event)
    {
        return Some(Message::PageConfirmation(down));
    }
    match event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Tab),
            modifiers,
            ..
        }) if status == iced::event::Status::Ignored
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo() =>
        {
            Some(Message::MoveFocus(modifiers.shift()))
        }
        // A focused input captures Escape before the subscription receives it.
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            ..
        }) => Some(Message::CancelAdd),
        _ => None,
    }
}

fn system_preference_stream() -> impl futures::Stream<Item = Message> {
    mundy::Preferences::stream(mundy::Interest::All).map(|preferences| {
        let accent = preferences
            .accent_color
            .0
            .map_or(Theme::Dark.palette().primary, |color| {
                Color::from_rgba(color.red as f32, color.green as f32, color.blue as f32, 1.0)
            });
        Message::SystemAppearance(SystemAppearance {
            dark: preferences.color_scheme.is_dark(),
            accent,
        })
    })
}

fn provider_event_stream() -> impl futures::Stream<Item = Message> {
    iced::stream::channel(8, async |mut output| {
        loop {
            let Ok(client) = Client::connect(centeralsync_core::APP_ID).await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            if client
                .register_app(centeralsync_core::APP_DISPLAY_NAME, Vec::new())
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let Ok(events) = client.event_client().await else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let mut sequence = 0;
            while let Ok(batch) = events
                .wait_events(sequence, 256, Duration::from_secs(30))
                .await
            {
                if let Some(last) = batch.last() {
                    sequence = last.sequence;
                }
                if batch.iter().any(|record| {
                    matches!(
                        &record.event,
                        Event::ResourceChanged(resource)
                            if resource.key.app_id == centeralsync_core::APP_ID
                    )
                }) && output.send(Message::SyncAll).await.is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

fn join_distinct_errors(errors: impl IntoIterator<Item = String>) -> Option<String> {
    let mut distinct = Vec::new();
    for error in errors {
        if !distinct.contains(&error) {
            distinct.push(error);
        }
    }
    (!distinct.is_empty()).then(|| distinct.join("; "))
}

async fn load() -> Result<Loaded, String> {
    let engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let sets = engine.sets().to_vec();
    let pending = engine
        .pending_creations()
        .map_err(|error| error.to_string());
    match engine.discover().await {
        Ok(discovery) => Ok(Loaded {
            pending,
            account_id: Some(discovery.account_id),
            sets,
            groups: discovery.groups,
            available: discovery.available,
            online: true,
            error: None,
        }),
        Err(error) => Ok(Loaded {
            pending,
            account_id: None,
            sets,
            groups: Vec::new(),
            available: Vec::new(),
            online: false,
            error: Some(error.to_string()),
        }),
    }
}

async fn pick_folder() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("Choose a folder to synchronize")
        .pick_folder()
        .await
        .map(|handle| handle.path().to_path_buf())
}

fn saved_configuration_outcome(
    saved_sets: Vec<SyncSet>,
    result: Result<SyncReport, String>,
    loaded: Result<Loaded, String>,
) -> SyncOutcome {
    let (report, sync_error) = match result {
        Ok(report) => (report, None),
        Err(error) => (SyncReport::default(), Some(error)),
    };
    sync_outcome_after_reload(
        saved_sets,
        report,
        sync_error,
        loaded,
        "Folder saved, but saved folders could not be reloaded",
    )
}

fn loaded_after_reload(
    saved_sets: Vec<SyncSet>,
    loaded: Result<Loaded, String>,
    reload_context: &str,
) -> (Loaded, Option<String>) {
    match loaded {
        Ok(loaded) => (loaded, None),
        Err(error) => {
            let error = format!("{reload_context}: {error}. Refresh to reload before syncing.");
            (
                Loaded {
                    pending: Err(error.clone()),
                    account_id: None,
                    sets: saved_sets,
                    groups: Vec::new(),
                    available: Vec::new(),
                    online: false,
                    error: Some(error.clone()),
                },
                Some(error),
            )
        }
    }
}

fn sync_outcome_after_reload(
    saved_sets: Vec<SyncSet>,
    report: SyncReport,
    sync_error: Option<String>,
    loaded: Result<Loaded, String>,
    reload_context: &str,
) -> SyncOutcome {
    let (loaded, reload_error) = loaded_after_reload(saved_sets, loaded, reload_context);
    SyncOutcome {
        loaded,
        report,
        error: join_distinct_errors(sync_error.into_iter().chain(reload_error)),
    }
}

async fn create_or_attach(
    path: PathBuf,
    name: String,
    groups: Vec<String>,
    attach: Option<AvailableSet>,
    account_id: Option<String>,
    mode: SyncMode,
    owner: native_completed::Owners,
) -> Result<SyncOutcome, String> {
    owner.new_operation();
    let mut engine = SyncEngine::open_default()
        .map_err(|error| error.to_string())?
        .with_existing_attachment_roots();
    let set = if let Some(available) = attach {
        engine
            .attach_set_for_account_with_mode(&available, name, path, groups, mode)
            .await
            .map_err(|error| error.to_string())?
    } else if let Some(account_id) = account_id {
        engine
            .add_set_for_account_with_mode(&account_id, name, path, groups, mode)
            .await
            .map_err(|error| error.to_string())?
    } else {
        engine
            .add_set_with_mode(name, path, groups, mode)
            .map_err(|error| error.to_string())?
    };
    // Capture only the configuration whose save already succeeded. A later
    // sync or reload failure must not turn this into another creation attempt.
    let saved_sets = engine.sets().to_vec();
    let (result, completed) = if set.account_id.is_some() {
        owner.sync(&mut engine, &set).await
    } else {
        (
            Err(
                "Saved locally without an account. Review and confirm its account before syncing."
                    .into(),
            ),
            None,
        )
    };
    let outcome = saved_configuration_outcome(saved_sets, result, load().await);
    drop(engine);
    if let Some(completed) = completed {
        completed.publish().await;
    }
    Ok(outcome)
}

async fn sync_one(id: String, owner: native_completed::Owners) -> Result<SyncOutcome, String> {
    owner.new_operation();
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let set = engine
        .sets()
        .iter()
        .find(|set| set.id == id)
        .cloned()
        .ok_or("Folder attachment changed")?;
    let (result, completed) = owner.sync(&mut engine, &set).await;
    let (report, error) = match result {
        Ok(report) => (report, None),
        Err(error) => (SyncReport::default(), Some(error)),
    };
    let saved_sets = engine.sets().to_vec();
    let outcome = sync_outcome_after_reload(
        saved_sets,
        report,
        error,
        load().await,
        "Local configuration could not be reloaded after the sync attempt",
    );
    drop(engine);
    if let Some(completed) = completed {
        completed.publish().await;
    }
    Ok(outcome)
}

fn sync_targets(sets: &[SyncSet], account_id: Option<&str>) -> Vec<(String, String)> {
    let mut name_counts = BTreeMap::new();
    for set in sets {
        *name_counts.entry(set.name.as_str()).or_insert(0_usize) += 1;
    }
    sets.iter()
        .filter(|set| can_sync(set, account_id))
        .map(|set| {
            let label = if name_counts
                .get(set.name.as_str())
                .copied()
                .unwrap_or_default()
                > 1
            {
                format!("{} ({})", set.name, set.local_root.display())
            } else {
                set.name.clone()
            };
            (set.id.clone(), label)
        })
        .collect()
}

fn skipped_account_notice(sets: &[SyncSet], account_id: Option<&str>) -> Option<String> {
    let skipped = sets
        .iter()
        .filter(|set| set.enabled && !can_sync(set, account_id))
        .map(|set| {
            format!(
                "{} ({}), account {}",
                set.name,
                set.local_root.display(),
                set.account_id.as_deref().unwrap_or("not confirmed")
            )
        })
        .collect::<Vec<_>>();
    (!skipped.is_empty()).then(|| {
        format!(
            "Not synced: {}. Review each folder's saved account.",
            skipped.join("; ")
        )
    })
}

async fn sync_all(
    scope: SyncScope,
    owner: native_completed::Owners,
) -> Result<AutoSyncOutcome, String> {
    owner.new_operation();
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let account_id = scope.account_id.as_deref();
    let targets = sync_targets(engine.sets(), account_id);
    let skipped = skipped_account_notice(engine.sets(), account_id);
    let mut scope_stable = scope.matches(account_id, engine.sets());
    let mut completed = 0;
    let mut report = SyncReport::default();
    let mut errors = Vec::new();
    let mut completed_views = Vec::new();
    for (id, label) in targets {
        let Some(set) = engine.sets().iter().find(|set| set.id == id).cloned() else {
            errors.push(format!("{label}: folder attachment changed"));
            scope_stable = false;
            continue;
        };
        let (result, view) = owner.sync(&mut engine, &set).await;
        if let Some(view) = view {
            completed_views.push(view);
        }
        let current = match result {
            Ok(report) => report,
            Err(error) => {
                errors.push(format!("{label}: {error}"));
                scope_stable = false;
                continue;
            }
        };
        completed += 1;
        // Core reloads its configuration for each call. In particular, a set
        // disabled during that reload returns Ok(default) without scanning.
        scope_stable &= scope.matches(account_id, engine.sets());
        report.uploaded += current.uploaded;
        report.downloaded += current.downloaded;
        report.deleted_local += current.deleted_local;
        report.deleted_remote += current.deleted_remote;
        report.conflicts += current.conflicts;
        report.preserved_local.extend(current.preserved_local);
    }
    let saved_sets = engine.sets().to_vec();
    let outcome = sync_outcome_after_reload(
        saved_sets,
        report,
        join_distinct_errors(errors.into_iter().chain(skipped)),
        load().await,
        "Local configuration could not be reloaded after the sync attempt",
    );
    let quiet = scope_stable && quiet_full_sync(&scope, completed, &outcome);
    drop(engine);
    for view in completed_views {
        view.publish().await;
    }
    Ok(AutoSyncOutcome { outcome, quiet })
}

fn remove_reviewed_set(engine: &mut SyncEngine, expected: &SyncSet) -> Result<Vec<SyncSet>, String> {
    engine
        .remove_set_expected(expected)
        .map_err(|error| error.to_string())?;
    Ok(engine.sets().to_vec())
}

async fn remove(expected: SyncSet) -> Result<Loaded, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let saved_sets = remove_reviewed_set(&mut engine, &expected)?;
    Ok(loaded_after_reload(
        saved_sets,
        load().await,
        "Folder removed from this device, but saved folders could not be reloaded",
    )
    .0)
}

fn folder_opener_path(path: &std::path::Path) -> Result<PathBuf, String> {
    // Explorer accepts the saved shell path. Canonicalizing an ordinary Windows
    // path manufactures a verbatim filesystem prefix that shell apps may reject.
    // Preserve explicit namespaces and OS characters instead of stripping or
    // re-encoding them; this does not promise Explorer supports every namespace.
    #[cfg(target_os = "windows")]
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::absolute(path).map_err(|error| format!("Cannot open folder: {error}"))?
    };
    #[cfg(not(target_os = "windows"))]
    let path = path
        .canonicalize()
        .map_err(|error| format!("Cannot open folder: {error}"))?;
    let metadata =
        std::fs::metadata(&path).map_err(|error| format!("Cannot open folder: {error}"))?;
    if !metadata.is_dir() {
        return Err("Cannot open folder: selected path is not a directory".into());
    }
    Ok(path)
}

async fn open_folder(path: PathBuf) -> Result<(), String> {
    let path = folder_opener_path(&path)?;
    #[cfg(target_os = "windows")]
    let command = "explorer";
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let command = "xdg-open";
    let status = tokio::process::Command::new(command)
        .arg(path)
        .status()
        .await
        .map_err(|error| format!("Cannot open folder: {error}"))?;
    if !status.success() {
        return Err(format!("Folder opener returned {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OwnedDirectory(PathBuf);
    impl Drop for OwnedDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn owned_directory(label: &str) -> OwnedDirectory {
        let root = std::env::temp_dir().join(format!(
            "centeralsync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        OwnedDirectory(root)
    }

    #[test]
    fn folder_opening_preserves_selected_paths_and_validates_directories() {
        use std::path::Path;
        #[cfg(target_os = "windows")]
        use std::path::{Component, Prefix};

        let directory = owned_directory("folder-opener");
        let selected = directory.0.join("chosen folder Ω");
        std::fs::create_dir(&selected).unwrap();
        #[cfg(target_os = "windows")]
        {
            assert!(matches!(
                selected.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _))
            ));

            // This is the original picker/config path, not its filesystem-only alias.
            assert_eq!(folder_opener_path(&selected).unwrap(), selected);
            let verbatim = selected.canonicalize().unwrap();
            assert!(matches!(
                verbatim.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _))
            ));
            assert_ne!(verbatim, selected);
            // An explicit namespace is never stripped or silently redirected.
            assert_eq!(folder_opener_path(&verbatim).unwrap(), verbatim);
        }
        #[cfg(not(target_os = "windows"))]
        assert_eq!(
            folder_opener_path(&selected).unwrap(),
            selected.canonicalize().unwrap()
        );

        // Resolve relative input without changing the process-wide directory.
        let current = std::env::current_dir().unwrap();
        #[cfg(target_os = "windows")]
        let expected = std::path::absolute(".").unwrap();
        #[cfg(not(target_os = "windows"))]
        let expected = current.canonicalize().unwrap();
        assert_eq!(folder_opener_path(Path::new(".")).unwrap(), expected);
        assert_eq!(std::env::current_dir().unwrap(), current);
        assert!(folder_opener_path(&directory.0.join("missing")).is_err());
        let file = directory.0.join("ordinary file Ω");
        std::fs::write(&file, b"not a directory").unwrap();
        assert_eq!(
            folder_opener_path(&file).unwrap_err(),
            "Cannot open folder: selected path is not a directory"
        );

        // A saved folder path must never become a file-opener request when its
        // directory is replaced. Recreating the directory makes retry usable.
        std::fs::remove_dir(&selected).unwrap();
        std::fs::write(&selected, b"replacement file").unwrap();
        assert_eq!(
            folder_opener_path(&selected).unwrap_err(),
            "Cannot open folder: selected path is not a directory"
        );
        std::fs::remove_file(&selected).unwrap();
        std::fs::create_dir(&selected).unwrap();
        assert!(folder_opener_path(&selected).is_ok());
    }

    type DiscoveryCounter = std::sync::Arc<std::sync::atomic::AtomicUsize>;

    fn responsive_pending_discovery() -> (
        Task<Result<Loaded, String>>,
        DiscoveryCounter,
        DiscoveryCounter,
        DiscoveryCounter,
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let polls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let completions = Arc::new(AtomicUsize::new(0));
        let polled = polls.clone();
        let guard = Dropped(drops.clone());
        let completed = completions.clone();
        let future = futures::future::poll_fn(move |_| {
            // Keep the guard inside the actual future until cancellation/disposal.
            let _keep_alive = &guard;
            polled.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::<Result<Loaded, String>>::Pending
        });
        (
            Task::perform(future, move |result| {
                completed.fetch_add(1, Ordering::SeqCst);
                result
            }),
            polls,
            drops,
            completions,
        )
    }

    fn drive_discovery_until_started<S>(
        stream: &mut S,
        polls: &DiscoveryCounter,
        completions: &DiscoveryCounter,
    ) where
        S: futures::Stream<Item = iced_runtime::Action<Message>> + Unpin,
    {
        use std::sync::{Arc, atomic::Ordering, mpsc};
        use std::task::Context;

        struct Wake(mpsc::SyncSender<()>);
        impl futures::task::ArcWake for Wake {
            fn wake_by_ref(wake: &Arc<Self>) {
                // Coalesce task-issued wakes without blocking or generating our own.
                let _ = wake.0.try_send(());
            }
        }

        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "require a fresh start witness"
        );
        let (wake_tx, wake_rx) = mpsc::sync_channel(1);
        let waker = futures::task::waker(Arc::new(Wake(wake_tx)));
        let mut context = Context::from_waker(&waker);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                Instant::now() < deadline,
                "discovery did not start before the deadline"
            );
            assert!(
                stream.poll_next_unpin(&mut context).is_pending(),
                "the owned fake task must remain pending without emitting a result"
            );
            assert_eq!(completions.load(Ordering::SeqCst), 0);

            // This counter changes only inside the owned future's poll closure.
            // Iced may yield before reaching it; an outer Pending is not a start.
            if polls.load(Ordering::SeqCst) > 0 {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "discovery did not start before the deadline"
            );
            wake_rx
                .recv_timeout(remaining)
                .expect("the pending task did not request another poll before the deadline");
        }
    }

    // Exhaustive destructuring makes an added State field a compile-time reminder
    // to extend the stale-message oracle. Handle state is inspected separately from
    // its ticket; retaining/canceling the actual stream additionally tests ownership.
    fn responsive_discovery_snapshot(state: &State) -> String {
        let State {
            native_completed: _,
            direction,
            sharing,
            pending_setup,
            account_id,
            draft_account_id,
            draft_available_groups,
            draft_path,
            account_review,
            confirming_account,
            sets,
            groups,
            available,
            selected,
            creating,
            add_cancel_epoch,
            form_generation,
            form_operation,
            pending_attach,
            draft_name,
            draft_mode,
            draft_groups,
            busy,
            syncing,
            auto_sync,
            single_sync_target,
            operation_label,
            pending_control,
            online,
            discovering,
            notice,
            action_error,
            action_error_generation,
            action_error_scroll,
            form_error,
            system_dark,
            accent,
            width,
            background_discovery,
            background_discovery_sequence,
        } = state;
        let AutoSyncSchedule {
            generation,
            sequence,
            active,
            due,
            quiet_delay,
            pending,
        } = auto_sync;
        let background = background_discovery
            .as_ref()
            .map(|owner| (owner.ticket, owner.abort.is_aborted()));
        format!(
            "direction={direction:?};sharing={sharing:?};pending_setup={pending_setup:?};account_id={account_id:?};draft_account_id={draft_account_id:?};\
             draft_available_groups={draft_available_groups:?};draft_path={draft_path:?};\
             account_review={account_review:?};confirming_account={confirming_account:?};\
             sets={sets:?};groups={groups:?};available={available:?};selected={selected:?};\
             creating={creating:?};add_cancel_epoch={add_cancel_epoch:?};form_generation={form_generation:?};\
             form_operation={form_operation:?};pending_attach={pending_attach:?};\
             draft_name={draft_name:?};draft_mode={draft_mode:?};draft_groups={draft_groups:?};busy={busy:?};\
             syncing={syncing:?};single_sync_target={single_sync_target:?};\
             operation_label={operation_label:?};pending_control={pending_control:?};\
             online={online:?};discovering={discovering:?};notice={notice:?};\
             action_error={action_error:?};action_error_generation={action_error_generation:?};\
             action_error_scroll={action_error_scroll:?};\
             form_error={form_error:?};\
             system_dark={system_dark:?};accent={accent:?};width={width:?};\
             generation={generation:?};sequence={sequence:?};active={active:?};\
             due={due:?};quiet_delay={quiet_delay:?};pending={pending:?};\
             background={background:?};\
             background_discovery_sequence={background_discovery_sequence:?}"
        )
    }

    fn responsive_empty_state(now: Instant) -> State {
        let (mut state, initial_load) = boot();
        drop(initial_load);
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets.clear();
        drop(update_at(&mut state, Message::Loaded(Ok(loaded)), now));
        assert!(!state.busy && !has_sync_targets(&state));
        state.auto_sync.due = now;
        state
    }

    #[test]
    fn opening_or_reopening_draft_aborts_the_polled_background_task_without_a_callback() {
        use futures::FutureExt;
        use std::sync::atomic::Ordering;

        for reopening in [false, true] {
            let now = Instant::now();
            let mut state = responsive_empty_state(now);
            if reopening {
                drop(update_at(&mut state, Message::Add, now));
                drop(update_at(
                    &mut state,
                    Message::DraftName("Keep the draft".into()),
                    now,
                ));
                state.draft_path = Some(PathBuf::from("unopened-fixture-folder"));
                state.draft_groups.insert("draft-group".into());
                state.form_error = Some("Keep this validation error".into());
            }
            let draft = (
                state.draft_account_id.clone(),
                state.draft_name.clone(),
                state.draft_path.clone(),
                state.draft_groups.clone(),
                state.form_error.clone(),
                state.form_generation,
            );
            let (fake, polls, drops, completions) = responsive_pending_discovery();
            let task = start_background_discovery(&mut state, fake);
            assert!(state.busy && state.syncing && state.discovering);
            assert!(
                !state
                    .background_discovery
                    .as_ref()
                    .unwrap()
                    .abort
                    .is_aborted()
            );
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            drive_discovery_until_started(&mut stream, &polls, &completions);
            assert!(polls.load(Ordering::SeqCst) >= 1);
            assert_eq!(drops.load(Ordering::SeqCst), 0);

            let focus = update_at(&mut state, Message::Add, now);
            assert_eq!(focus.units(), 1, "Add still emits its real focus operation");
            drop(focus);
            assert!(state.creating);
            assert!(!state.busy && !state.syncing && !state.discovering);
            assert!(state.background_discovery.is_none());
            if reopening {
                assert_eq!(
                    (
                        state.draft_account_id.clone(),
                        state.draft_name.clone(),
                        state.draft_path.clone(),
                        state.draft_groups.clone(),
                        state.form_error.clone(),
                        state.form_generation,
                    ),
                    draft,
                    "reopening must preserve the existing draft"
                );
            }
            assert!(
                matches!(stream.next().now_or_never(), Some(None)),
                "the original polled task terminates without producing a Message"
            );
            assert_eq!(completions.load(Ordering::SeqCst), 0);
            drop(stream);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn stale_discovery_callbacks_change_no_state_focus_or_pending_schedule() {
        use futures::FutureExt;
        use std::sync::atomic::Ordering;

        let mut renderer = focus_test_renderer();
        for scenario in ["chooser", "save", "newer-poll", "idle-pending-hint"] {
            for succeeds in [false, true] {
                let now = Instant::now();
                let mut state = responsive_empty_state(now);
                let (fake, polls, drops, completions) = responsive_pending_discovery();
                let task = start_background_discovery(&mut state, fake);
                let stale_ticket = state.background_discovery.as_ref().unwrap().ticket;
                let mut old_stream = iced_runtime::task::into_stream(task).unwrap();
                drive_discovery_until_started(&mut old_stream, &polls, &completions);
                assert!(polls.load(Ordering::SeqCst) >= 1);
                drop(update_at(&mut state, Message::Add, now));
                assert!(matches!(old_stream.next().now_or_never(), Some(None)));
                drop(old_stream);
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                assert_eq!(completions.load(Ordering::SeqCst), 0);

                drop(update_at(
                    &mut state,
                    Message::DraftName("Draft must survive".into()),
                    now,
                ));
                state.draft_groups.insert("group-draft".into());
                let mut replacement = None;
                match scenario {
                    "chooser" | "save" => {
                        // Construct the ordinary native-picker task but never poll it.
                        let picker = update_at(&mut state, Message::ChooseFolder, now);
                        assert_eq!(picker.units(), 1);
                        drop(picker);
                        let generation = state.form_generation;
                        assert_eq!(
                            state.form_operation,
                            Some(FormOperation::Choosing(generation))
                        );
                        if scenario == "save" {
                            // Deliver the normal picker completion, then leave the
                            // resulting real save task unpolled.
                            let save = update_at(
                                &mut state,
                                Message::FolderChosen(
                                    generation,
                                    Some(PathBuf::from("unopened-fixture-folder")),
                                ),
                                now,
                            );
                            assert_eq!(save.units(), 1);
                            drop(save);
                            assert_eq!(
                                state.form_operation,
                                Some(FormOperation::Saving(generation))
                            );
                        }
                    }
                    "newer-poll" => {
                        drop(update_at(&mut state, Message::CancelAdd, now));
                        let (fake, polls, drops, completions) = responsive_pending_discovery();
                        let task = start_background_discovery(&mut state, fake);
                        assert_ne!(
                            state.background_discovery.as_ref().unwrap().ticket,
                            stale_ticket
                        );
                        let mut stream = iced_runtime::task::into_stream(task).unwrap();
                        drive_discovery_until_started(&mut stream, &polls, &completions);
                        assert!(polls.load(Ordering::SeqCst) >= 1);
                        replacement = Some((stream, drops, completions));
                    }
                    "idle-pending-hint" => {
                        drop(update_at(&mut state, Message::CancelAdd, now));
                        assert!(!state.busy && !state.creating && !has_sync_targets(&state));
                    }
                    _ => unreachable!(),
                }

                // A stale result must return before generic pending-hint scheduling.
                state.auto_sync.pending = true;
                state.auto_sync.due = now - Duration::from_secs(1);
                state.notice = Some("Current status".into());
                state.action_error = Some("Current foreground error".into());
                state.form_error = Some("Current draft validation".into());
                state.width = 560.0;
                let before = responsive_discovery_snapshot(&state);
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus("centeralsync-control-1:"),
                );
                let focused = focused_ids(&mut ui, &renderer);
                if matches!(scenario, "newer-poll" | "idle-pending-hint") {
                    assert_eq!(
                        focused,
                        [iced::advanced::widget::Id::from("centeralsync-control-1:")]
                    );
                }
                let cache = ui.into_cache();
                let result = if succeeds {
                    let mut foreign = existing_space_outcome().loaded;
                    foreign.account_id = Some("stale-foreign-account".into());
                    foreign.sets = vec![saved_space("stale", "Stale", "stale-folder")];
                    foreign.error = Some("Stale successful payload status".into());
                    Ok(foreign)
                } else {
                    Err("Stale failed discovery".into())
                };
                let task = update_at(&mut state, Message::Discovered(stale_ticket, result), now);
                assert_eq!(task.units(), 0, "{scenario}: stale callback emitted work");
                assert_eq!(
                    responsive_discovery_snapshot(&state),
                    before,
                    "{scenario}: stale callback mutated state"
                );
                let mut ui = test_ui(&state, cache, &mut renderer);
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    focused,
                    "{scenario}: stale callback moved focus"
                );
                drop(ui);

                if let Some((mut stream, drops, completions)) = replacement {
                    assert!(
                        stream.next().now_or_never().is_none(),
                        "a stale callback must not cancel the newer discovery"
                    );
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(completions.load(Ordering::SeqCst), 0);
                    // Prove the retained handle still owns this actual stream.
                    drop(update_at(&mut state, Message::Add, now));
                    assert!(matches!(stream.next().now_or_never(), Some(None)));
                    drop(stream);
                    assert_eq!(drops.load(Ordering::SeqCst), 1);
                    assert_eq!(completions.load(Ordering::SeqCst), 0);
                }
            }
        }
    }

    #[test]
    fn invalid_draft_actions_do_not_abort_the_owned_background_task() {
        use futures::FutureExt;
        use std::sync::atomic::Ordering;

        for scenario in [
            "choose-without-form",
            "retry-without-form",
            "retry-without-path",
        ] {
            let now = Instant::now();
            let mut state = responsive_empty_state(now);
            if scenario == "retry-without-path" {
                drop(update_at(&mut state, Message::Add, now));
                assert!(state.creating && state.draft_path.is_none());
            }
            let (fake, polls, drops, completions) = responsive_pending_discovery();
            let task = start_background_discovery(&mut state, fake);
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            drive_discovery_until_started(&mut stream, &polls, &completions);
            assert!(polls.load(Ordering::SeqCst) >= 1);
            let before = responsive_discovery_snapshot(&state);
            let message = if scenario == "choose-without-form" {
                Message::ChooseFolder
            } else {
                Message::RetrySave
            };
            assert_eq!(update_at(&mut state, message, now).units(), 0);
            assert_eq!(
                responsive_discovery_snapshot(&state),
                before,
                "{scenario}: invalid input changed ownership or state"
            );
            assert!(stream.next().now_or_never().is_none());
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            assert_eq!(completions.load(Ordering::SeqCst), 0);

            // Release through a valid public action, not by reaching into the handle.
            drop(update_at(&mut state, Message::Add, now));
            assert!(matches!(stream.next().now_or_never(), Some(None)));
            drop(stream);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert_eq!(completions.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn local_folder_controls_abort_only_the_background_poll_through_actual_keyboard_actions() {
        use futures::FutureExt;
        use iced::advanced::widget::Id;
        use std::sync::atomic::Ordering;

        let mut renderer = focus_test_renderer();
        for online in [false, true] {
            for action in ["body-add", "header-add", "choose", "retry", "name-submit"] {
                let now = Instant::now();
                let mut state = responsive_empty_state(now);
                state.online = online;
                if !online {
                    state.account_id = None;
                }
                let is_add = action.ends_with("add");
                if !is_add {
                    drop(update_at(&mut state, Message::Add, now));
                    drop(update_at(
                        &mut state,
                        Message::DraftName("Keep my folder name".into()),
                        now,
                    ));
                    // A retained path makes Retry save the Name field's primary
                    // action. The Choose/Name-submit cases exercise a fresh draft.
                    if action == "retry" {
                        state.draft_path = Some("unopened-ui-fixture-folder".into());
                    }
                    state.draft_groups.insert("captured-group".into());
                }
                let captured = (
                    state.draft_account_id.clone(),
                    state.draft_available_groups.clone(),
                    state.draft_name.clone(),
                    state.draft_groups.clone(),
                    state.draft_path.clone(),
                );
                let control = match action {
                    "body-add" if online => "sync-empty-primary:add",
                    "body-add" => "sync-empty-secondary:add",
                    "header-add" => "centeralsync-control-1:",
                    "choose" => "centeralsync-control-8:",
                    "retry" => "sync-retry-save",
                    "name-submit" => "sync-name",
                    _ => unreachable!(),
                };
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(&mut ui, &renderer, keyboard::focus(control));
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    [Id::from(control)],
                    "{action}"
                );
                let cache = ui.into_cache();

                // Direct admission also models a poll already in flight when a draft
                // is restored; ordinary Tick now defers new polls for an open draft.
                let (fake, polls, drops, completions) = responsive_pending_discovery();
                let task = start_background_discovery(&mut state, fake);
                let mut stream = iced_runtime::task::into_stream(task).unwrap();
                drive_discovery_until_started(&mut stream, &polls, &completions);
                assert!(polls.load(Ordering::SeqCst) >= 1);
                let mut ui = test_ui(&state, cache, &mut renderer);
                assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(control)]);
                let messages = press_enter(&mut ui, &mut renderer);
                assert_eq!(
                    messages.len(),
                    1,
                    "{action}/{online}: poll must permit local input"
                );
                assert!(matches!(
                    (&messages[0], action),
                    (Message::Add, "body-add" | "header-add")
                        | (Message::ChooseFolder, "choose" | "name-submit")
                        | (Message::RetrySave, "retry")
                ));
                let cache = ui.into_cache();
                let task = update_at(&mut state, messages.into_iter().next().unwrap(), now);
                assert!(state.background_discovery.is_none());
                assert!(!state.syncing && !state.discovering);
                assert!(matches!(stream.next().now_or_never(), Some(None)));
                drop(stream);
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                assert_eq!(completions.load(Ordering::SeqCst), 0);

                if is_add {
                    assert!(state.creating && !state.busy && state.form_operation.is_none());
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    apply_focus_task(&mut ui, &renderer, task);
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-name")]);
                    assert_eq!(state.draft_account_id, state.account_id);
                } else {
                    // Do not poll either the actual native chooser or save task.
                    assert_eq!(task.units(), 1);
                    drop(task);
                    assert!(state.busy && state.creating);
                    assert_eq!(
                        state.form_operation,
                        Some(if action == "retry" {
                            FormOperation::Saving(state.form_generation)
                        } else {
                            FormOperation::Choosing(state.form_generation)
                        }),
                    );
                    assert_eq!(
                        (
                            state.draft_account_id.clone(),
                            state.draft_available_groups.clone(),
                            state.draft_name.clone(),
                            state.draft_groups.clone(),
                            state.draft_path.clone(),
                        ),
                        captured,
                        "{action}: admission must retain captured draft ownership"
                    );
                    if action != "retry" {
                        // Mount the actual disabled chooser state before cancellation.
                        let cache = test_ui(&state, cache, &mut renderer).into_cache();
                        let generation = state.form_generation;
                        let focus =
                            update_at(&mut state, Message::FolderChosen(generation, None), now);
                        assert!(state.creating && !state.busy && state.form_operation.is_none());
                        assert!(!state.syncing && !state.discovering);
                        assert!(state.background_discovery.is_none());
                        assert_eq!(
                            (
                                state.draft_account_id.clone(),
                                state.draft_available_groups.clone(),
                                state.draft_name.clone(),
                                state.draft_groups.clone(),
                                state.draft_path.clone(),
                            ),
                            captured,
                            "{action}: picker cancellation must retain the same draft"
                        );
                        let mut ui = test_ui(&state, cache, &mut renderer);
                        apply_focus_task(&mut ui, &renderer, focus);
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-name")]);
                        let messages = press_enter(&mut ui, &mut renderer);
                        assert!(matches!(messages.as_slice(), [Message::ChooseFolder]));
                        drop(ui);
                        let picker =
                            update_at(&mut state, messages.into_iter().next().unwrap(), now);
                        assert_eq!(picker.units(), 1);
                        drop(picker); // The real native dialog is never polled here.
                        assert_eq!(
                            state.form_operation,
                            Some(FormOperation::Choosing(state.form_generation))
                        );
                        assert!(state.busy && state.form_generation != generation);
                        assert!(!state.syncing && !state.discovering);
                        assert!(state.background_discovery.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn local_controls_preserve_initial_manual_and_real_sync_serialization() {
        let mut renderer = focus_test_renderer();
        for phase in ["initial", "manual", "real-sync"] {
            let now = Instant::now();
            let mut state = match phase {
                "initial" => {
                    let (state, load) = boot();
                    drop(load);
                    state
                }
                "manual" => {
                    let mut state = responsive_empty_state(now);
                    drop(update_at(&mut state, Message::Add, now));
                    state.draft_path = Some("unopened-ui-fixture-folder".into());
                    drop(update_at(&mut state, Message::Refresh, now));
                    state
                }
                "real-sync" => {
                    let mut state = editing_space(false);
                    state.draft_path = Some("unopened-ui-fixture-folder".into());
                    state.auto_sync.due = now;
                    drop(update_at(&mut state, Message::Tick, now));
                    state
                }
                _ => unreachable!(),
            };
            assert!(state.busy && state.background_discovery.is_none());
            let before = responsive_discovery_snapshot(&state);
            let controls: &[&str] = if phase == "initial" {
                &[
                    "sync-empty-primary:refresh",
                    "sync-empty-secondary:add",
                    "centeralsync-control-1:",
                ]
            } else {
                &[
                    "centeralsync-control-8:",
                    "sync-retry-save",
                    "sync-name",
                    "sync-refresh",
                ]
            };
            for control in controls {
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(&mut ui, &renderer, keyboard::focus(*control));
                assert!(
                    press_enter(&mut ui, &mut renderer).is_empty(),
                    "{phase}/{control}"
                );
            }
            for message in [Message::ChooseFolder, Message::RetrySave] {
                assert_eq!(update_at(&mut state, message, now).units(), 0);
                assert_eq!(responsive_discovery_snapshot(&state), before);
            }
            if phase == "real-sync" {
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus("centeralsync-control-1:"),
                );
                let messages = press_enter(&mut ui, &mut renderer);
                assert!(matches!(messages.as_slice(), [Message::Add]));
                drop(ui);
                drop(update_at(
                    &mut state,
                    messages.into_iter().next().unwrap(),
                    now,
                ));
                assert_eq!(
                    responsive_discovery_snapshot(&state),
                    before,
                    "existing draft navigation must retain the real sync owner"
                );
            } else {
                assert_eq!(update_at(&mut state, Message::Add, now).units(), 0);
                assert_eq!(responsive_discovery_snapshot(&state), before);
            }
        }
    }

    #[test]
    fn open_empty_draft_defers_discovery_without_consuming_pending_hints() {
        let now = Instant::now();
        let mut state = responsive_empty_state(now);
        drop(update_at(&mut state, Message::Add, now));
        state.auto_sync.hint(now);
        let before = responsive_discovery_snapshot(&state);
        for later in [now, now + Duration::from_secs(60)] {
            assert_eq!(update_at(&mut state, Message::Tick, later).units(), 0);
            assert_eq!(responsive_discovery_snapshot(&state), before);
        }
        assert!(state.auto_sync.pending && state.background_discovery.is_none());
        drop(update_at(&mut state, Message::CancelAdd, now));
        assert!(
            state.background_discovery.is_some(),
            "closing the draft resumes a retained hint"
        );
        assert!(state.busy && state.syncing && state.discovering);
        assert!(!state.auto_sync.pending);
    }

    #[test]
    fn matching_discovery_completion_releases_its_status_without_unlocking_a_form_owner() {
        let now = Instant::now();
        for owner in ["chooser", "save", "confirmation"] {
            for succeeds in [false, true] {
                let mut state = responsive_empty_state(now);
                let (fake, _, _, _) = responsive_pending_discovery();
                drop(start_background_discovery(&mut state, fake));
                let ticket = state.background_discovery.as_ref().unwrap().ticket;
                // Defensive coexistence: valid local admission revokes the poll,
                // but a matching completion must still settle if a form owns busy.
                state.creating = true;
                state.form_generation = 7;
                match owner {
                    "chooser" => state.form_operation = Some(FormOperation::Choosing(7)),
                    "save" => state.form_operation = Some(FormOperation::Saving(7)),
                    "confirmation" => state.confirming_account = Some(7),
                    _ => unreachable!(),
                }
                state.operation_label = Some("Current local operation".into());
                state.notice = Some("Retain this status".into());
                let result = if succeeds {
                    Ok(existing_space_outcome().loaded)
                } else {
                    Err("Discard this background failure".into())
                };
                // Compare every field after only the poll's owned status is removed.
                state.background_discovery = None;
                state.syncing = false;
                state.discovering = false;
                let expected = responsive_discovery_snapshot(&state);
                // Restore the owner with a fresh handle, keeping the same ticket.
                let (_, abort) = Task::<Result<Loaded, String>>::none().abortable();
                state.background_discovery = Some(BackgroundDiscovery { ticket, abort });
                state.syncing = true;
                state.discovering = true;
                assert_eq!(
                    update_at(&mut state, Message::Discovered(ticket, result), now).units(),
                    0
                );
                assert_eq!(
                    responsive_discovery_snapshot(&state),
                    expected,
                    "{owner}/{succeeds}"
                );
                assert!(state.busy && state.background_discovery.is_none());
            }
        }
    }

    fn complete_background_discovery(
        state: &mut State,
        result: Result<Loaded, String>,
        now: Instant,
    ) -> Task<Message> {
        let ticket = state
            .background_discovery
            .as_ref()
            .expect("a Tick owns discovery")
            .ticket;
        update_at(state, Message::Discovered(ticket, result), now)
    }

    type TestUi<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;

    #[test]
    fn minimum_create_form_keeps_name_and_actions_visible_with_optional_captures() {
        use iced::advanced::renderer::Headless;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};
        use std::io::Write as _;

        struct Probe {
            scroll_id: Id,
            scroll: Option<(Rectangle, Vector)>,
            caption: Option<Rectangle>,
            error_text: Option<String>,
            errors: Vec<Rectangle>,
            controls: Vec<(Id, Rectangle)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&self.scroll_id) {
                    assert!(self.scroll.replace((bounds, offset)).is_none());
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if value == "Name (optional)" {
                    assert!(self.caption.replace(bounds).is_none());
                }
                if self.error_text.as_deref() == Some(value) {
                    self.errors.push(bounds);
                }
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push((id.clone(), bounds));
                }
            }
        }
        impl Probe {
            fn control(&self, id: &'static str) -> Rectangle {
                let matching: Vec<_> = self
                    .controls
                    .iter()
                    .filter(|(found, _)| *found == Id::new(id))
                    .collect();
                assert_eq!(matching.len(), 1, "one mounted control for {id}");
                matching[0].1
            }
        }
        fn assert_inside(inner: Rectangle, outer: Rectangle, what: &str) {
            assert!(inner.width > 0.0 && inner.height > 0.0, "{what}: {inner:?}");
            assert!(
                inner.x >= outer.x - 1.0
                    && inner.y >= outer.y - 1.0
                    && inner.x + inner.width <= outer.x + outer.width + 1.0
                    && inner.y + inner.height <= outer.y + outer.height + 1.0,
                "{what} must fit: inner={inner:?}, outer={outer:?}"
            );
        }

        fn begin_unpolled_save(state: &mut State) -> u64 {
            drop(update(state, Message::ChooseFolder));
            let generation = state.form_generation;
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Choosing(generation))
            );
            drop(update(
                state,
                Message::FolderChosen(generation, Some(PathBuf::from("chosen-folder"))),
            ));
            assert!(state.busy);
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            generation
        }

        static FONT_LOADED: std::sync::Once = std::sync::Once::new();
        FONT_LOADED.call_once(|| {
            iced::advanced::graphics::text::font_system()
                .write()
                .expect("the production font database must be available")
                .load_font(std::borrow::Cow::Borrowed(include_bytes!(
                    "../../centeral/assets/SpaceGrotesk.ttf"
                )));
        });
        let mut renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
            iced::Font::with_name("Space Grotesk"),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("the existing CPU renderer supports minimum-layout tests");
        let capture_directory =
            std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR").map(PathBuf::from);
        if let Some(directory) = &capture_directory {
            assert!(
                directory.is_dir(),
                "capture directory must be pre-created by this run"
            );
        }

        // 560 is the native minimum; 520 is an additional narrower stress case.
        for width in [560.0, 520.0] {
            let size = Size::new(width, 480.0);
            let root = Rectangle::with_size(size);
            for dark in [false, true] {
                let mut state = responsive_empty_state(Instant::now());
                state.width = width;
                state.system_dark = dark;
                state.accent = if dark { Theme::Dark } else { Theme::Light }
                    .palette()
                    .primary;
                let mut initial_focus = Some(update(&mut state, Message::Add));
                let mut cache = iced_runtime::user_interface::Cache::default();
                for stage in ["blank", "filled", "error", "name-limit"] {
                    if stage == "filled" {
                        let task = update(&mut state, Message::DraftName("Project notes".into()));
                        assert_eq!(task.units(), 0, "typing must not start external work");
                        drop(task);
                    } else if matches!(stage, "error" | "name-limit") {
                        let failure = if stage == "name-limit" {
                            drop(update(&mut state, Message::DraftName("a".repeat(241))));
                            centeralsync_core::Error::SyncNameTooLong.to_string()
                        } else {
                            "The folder could not be saved. Choose another folder.".into()
                        };
                        // Drive the real owned completion; picker and save futures are never polled.
                        let generation = begin_unpolled_save(&mut state);
                        cache =
                            TestUi::build(view(&state), size, cache, &mut renderer).into_cache();
                        initial_focus = Some(update(
                            &mut state,
                            Message::Configured(generation, Err(failure.clone())),
                        ));
                        assert_eq!(state.form_error.as_deref(), Some(failure.as_str()));
                        assert_eq!(state.notice, state.form_error);
                        assert_eq!(state.draft_path, Some(PathBuf::from("chosen-folder")));
                    }
                    assert!(state.creating && !state.busy && state.form_operation.is_none());
                    assert_eq!(
                        state.draft_path.is_some(),
                        matches!(stage, "error" | "name-limit")
                    );
                    assert!(state.sets.is_empty());
                    let expected_name = match stage {
                        "blank" => String::new(),
                        "filled" | "error" => "Project notes".into(),
                        "name-limit" => "a".repeat(241),
                        _ => unreachable!(),
                    };
                    assert_eq!(state.draft_name, expected_name);
                    let actual_theme = theme(&state);
                    let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    if let Some(focus) = initial_focus.take() {
                        apply_focus_task(&mut ui, &renderer, focus);
                    }
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
                    let mut probe = Probe {
                        scroll_id: Id::from(format!(
                            "sync-create-fields:{}",
                            state.form_generation
                        )),
                        scroll: None,
                        caption: None,
                        error_text: state.form_error.clone(),
                        errors: Vec::new(),
                        controls: Vec::new(),
                    };
                    ui.operate(&renderer, &mut probe);
                    let (viewport, offset) =
                        probe.scroll.expect("actual create-form scroll viewport");
                    assert_inside(viewport, root, "form viewport");
                    let visible = |bounds: Rectangle| Rectangle {
                        x: bounds.x - offset.x,
                        y: bounds.y - offset.y,
                        ..bounds
                    };
                    let caption = visible(probe.caption.expect("persistent Name caption"));
                    let field = visible(probe.control("sync-name"));
                    assert_inside(caption, viewport, "Name caption");
                    assert_inside(field, viewport, "Name field");
                    assert!(caption.y + caption.height <= field.y + 1.0);
                    if matches!(stage, "error" | "name-limit") {
                        // Configured keeps a secondary status notice as well as this first inline copy.
                        assert_eq!(probe.errors.len(), 2);
                        let error = visible(probe.errors[0]);
                        assert!(error.y >= field.y + field.height);
                        assert_inside(error, viewport, "complete owned-save error");
                        assert_inside(probe.control("sync-retry-save"), root, "saved-path retry");
                    } else {
                        assert!(probe.errors.is_empty());
                    }
                    for id in ["centeralsync-control-7:", "centeralsync-control-8:"] {
                        let action = probe.control(id);
                        assert_inside(action, root, id);
                        assert!(
                            action.y >= viewport.y + viewport.height - 1.0,
                            "{id} must remain below the scrolling form: action={action:?}, viewport={viewport:?}"
                        );
                    }
                    // Iced stores active/focused styles on the redraw event.
                    // Keep the same UI instance for this update, draw and capture.
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        &[iced::Event::Window(iced::window::Event::RedrawRequested(
                            Instant::now(),
                        ))],
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert!(
                        messages.is_empty(),
                        "capture redraw must not start app work"
                    );
                    ui.draw(
                        &mut renderer,
                        &actual_theme,
                        &renderer::Style {
                            text_color: actual_theme.palette().text,
                        },
                        mouse::Cursor::Unavailable,
                    );
                    // Ten optional captures; narrower stress cases only assert layout.
                    if width == 560.0
                        && let Some(directory) = &capture_directory
                    {
                        for scale in [1_u32, 2] {
                            if scale == 2 && stage != "filled" {
                                continue;
                            }
                            let physical = Size::new(560 * scale, 480 * scale);
                            let pixels = renderer.screenshot(
                                physical,
                                scale as f32,
                                actual_theme.palette().background,
                            );
                            assert_eq!(
                                pixels.len(),
                                physical.width as usize * physical.height as usize * 4
                            );
                            let appearance = if dark { "dark" } else { "light" };
                            let path = directory.join(format!(
                                "sync-create-{appearance}-{stage}-560x480-{scale}x.rgba"
                            ));
                            std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(path)
                                .expect("capture path must be fresh and owned by this run")
                                .write_all(&pixels)
                                .expect("write the actual offscreen RGBA pixels");
                        }
                    }
                    cache = ui.into_cache();
                }
            }
        }

        // A long failure starts beside Name and remains reachable through ordinary page/wheel input.
        let size = Size::new(520.0, 480.0);
        let mut state = editing_space(false);
        state.width = size.width;
        state.selected = Some("existing".into());
        let saved = state.sets.clone();
        let selected = state.selected.clone();
        let name = state.draft_name.clone();
        let groups = state.draft_groups.clone();
        let account = state.draft_account_id.clone();
        let cache =
            TestUi::build(view(&state), size, Default::default(), &mut renderer).into_cache();
        let generation = begin_unpolled_save(&mut state);
        let cache = TestUi::build(view(&state), size, cache, &mut renderer).into_cache();
        let message = (1..=18)
            .map(|line| format!("Failure detail {line}: the chosen folder could not be saved."))
            .collect::<Vec<_>>()
            .join("\n");
        let focus = update(&mut state, Message::Configured(generation, Err(message)));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert!(state.operation_label.is_none() && state.pending_attach.is_none());
        assert_eq!(state.sets, saved);
        assert_eq!(state.selected, selected);
        assert_eq!(state.draft_name, name);
        assert_eq!(state.draft_groups, groups);
        assert_eq!(state.draft_account_id, account);
        assert_eq!(state.draft_path, Some(PathBuf::from("chosen-folder")));
        assert_eq!(state.notice, state.form_error);
        let actual_theme = theme(&state);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, focus);
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let inspect = |ui: &mut TestUi<'_>, renderer: &iced::Renderer, state: &State| {
            let mut probe = Probe {
                scroll_id: Id::from(format!("sync-create-fields:{}", state.form_generation)),
                scroll: None,
                caption: None,
                error_text: state.form_error.clone(),
                errors: Vec::new(),
                controls: Vec::new(),
            };
            ui.operate(renderer, &mut probe);
            assert_eq!(probe.errors.len(), 2);
            probe
        };
        let initial = inspect(&mut ui, &renderer, &state);
        let (viewport, offset) = initial.scroll.unwrap();
        let error = initial.errors[0];
        let line_height = iced::advanced::text::LineHeight::default()
            .to_absolute(12.0.into())
            .0;
        assert!(
            error.height > viewport.height,
            "exercise actual overflowing error text"
        );
        let translated = |bounds: Rectangle, offset: Vector| Rectangle {
            x: bounds.x - offset.x,
            y: bounds.y - offset.y,
            ..bounds
        };
        assert_inside(
            translated(initial.caption.unwrap(), offset),
            viewport,
            "long-error caption",
        );
        assert_inside(
            translated(initial.control("sync-name"), offset),
            viewport,
            "long-error Name",
        );
        assert_inside(
            translated(
                Rectangle {
                    height: line_height,
                    ..error
                },
                offset,
            ),
            viewport,
            "first full line of owned-save error",
        );
        let last_line = Rectangle {
            y: error.y + error.height - line_height,
            height: line_height,
            ..error
        };
        let mut current_offset = offset;
        let maximum_pages = (error.height / viewport.height).ceil() as usize + 2;
        for _ in 0..maximum_pages {
            if last_line.y + line_height - current_offset.y <= viewport.y + viewport.height {
                break;
            }
            let cache = ui.into_cache();
            let page = update(&mut state, Message::PageConfirmation(true));
            ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, page);
            let observed = inspect(&mut ui, &renderer, &state);
            let (next_viewport, next_offset) = observed.scroll.unwrap();
            assert_eq!(next_viewport, viewport);
            assert_eq!(observed.errors[0], error);
            assert!(
                next_offset.y > current_offset.y,
                "ordinary paging must make progress"
            );
            current_offset = next_offset;
        }
        if last_line.y - current_offset.y < viewport.y {
            // A page boundary can split the final line; one ordinary upward wheel step reveals it.
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels {
                        x: 0.0,
                        y: line_height,
                    },
                })],
                mouse::Cursor::Available(viewport.center()),
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "scrolling feedback must not start application work"
            );
            assert_eq!(statuses, [iced::event::Status::Captured]);
            current_offset = inspect(&mut ui, &renderer, &state).scroll.unwrap().1;
        }
        assert_inside(
            translated(last_line, current_offset),
            viewport,
            "last full error line",
        );
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        redraw(&mut ui, &mut renderer, &actual_theme);
        drop(ui);
        assert_eq!(state.sets, saved);
        assert_eq!(state.selected, selected);
        assert_eq!(state.draft_name, name);
        assert_eq!(state.draft_groups, groups);
        assert_eq!(state.draft_account_id, account);
        assert_eq!(state.draft_path, Some(PathBuf::from("chosen-folder")));

        fn redraw(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer, theme: &Theme) {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "focus rendering must not start application work"
            );
            ui.draw(
                renderer,
                theme,
                &renderer::Style {
                    text_color: theme.palette().text,
                },
                mouse::Cursor::Unavailable,
            );
        }
        fn screenshot(renderer: &mut iced::Renderer, theme: &Theme) -> Vec<u8> {
            let pixels = renderer.screenshot(Size::new(560, 480), 1.0, theme.palette().background);
            assert_eq!(pixels.len(), 560 * 480 * 4);
            pixels
        }
        fn pixel(pixels: &[u8], x: u32, y: u32) -> Color {
            let offset = (y as usize * 560 + x as usize) * 4;
            assert_eq!(
                pixels[offset + 3],
                255,
                "sample the actual opaque rendered surface"
            );
            Color::from_rgb8(pixels[offset], pixels[offset + 1], pixels[offset + 2])
        }

        // These are real OS-accent edge cases. Pixel checks run even without capture output.
        for (dark, accent, case) in [
            (true, Color::BLACK, "dark-black"),
            (false, Color::WHITE, "light-white"),
        ] {
            let size = Size::new(560.0, 480.0);
            let root = Rectangle::with_size(size);
            let mut state = responsive_empty_state(Instant::now());
            state.width = size.width;
            state.system_dark = dark;
            state.accent = accent;
            let focus = update(&mut state, Message::Add);
            let typing = update(&mut state, Message::DraftName("Project notes".into()));
            assert_eq!(typing.units(), 0);
            drop(typing);
            assert!(state.creating && state.form_operation.is_none());
            assert!(state.draft_path.is_none() && state.sets.is_empty());
            let actual_theme = theme(&state);
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            let mut probe = Probe {
                scroll_id: Id::from(format!("sync-create-fields:{}", state.form_generation)),
                scroll: None,
                caption: None,
                error_text: state.form_error.clone(),
                errors: Vec::new(),
                controls: Vec::new(),
            };
            ui.operate(&renderer, &mut probe);
            let (viewport, offset) = probe.scroll.expect("actual create-form scroll viewport");
            let bounds = probe.control("sync-name");
            let field = Rectangle {
                x: bounds.x - offset.x,
                y: bounds.y - offset.y,
                ..bounds
            };
            assert_inside(field, viewport, "edge-accent Name field");
            assert_inside(viewport, root, "edge-accent form viewport");

            // The center of the top edge avoids rounded corners and the caret.
            // The 6px caption gap and 12px input padding leave clear adjacent samples.
            let x = field.center_x().floor() as u32;
            let border_y = field.y.ceil() as u32;
            assert!(field.y >= 2.0 && field.height > 5.0);
            let outer_y = field.y.floor() as u32 - 2;
            let inner_y = border_y + 4;
            for y in [border_y, outer_y, inner_y] {
                for area in [root, viewport] {
                    assert!(x as f32 >= area.x && y as f32 >= area.y);
                    assert!(
                        (x + 1) as f32 <= area.x + area.width
                            && (y + 1) as f32 <= area.y + area.height,
                        "the entire sampled pixel must be inside its actual viewport"
                    );
                }
            }

            redraw(&mut ui, &mut renderer, &actual_theme);
            let focused = screenshot(&mut renderer, &actual_theme);
            let edge = pixel(&focused, x, border_y);
            let inner = pixel(&focused, x, inner_y);
            let outer = pixel(&focused, x, outer_y);
            assert!(
                edge.relative_contrast(inner) >= 3.0,
                "{case}: focused border must contrast with actual input pixels"
            );
            assert!(
                edge.relative_contrast(outer) >= 3.0,
                "{case}: focused border must contrast with actual surrounding pixels"
            );

            // Transfer focus without pressing Cancel or starting any external task.
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus("centeralsync-control-7:"),
            );
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::new("centeralsync-control-7:")],
            );
            redraw(&mut ui, &mut renderer, &actual_theme);
            let unfocused = screenshot(&mut renderer, &actual_theme);
            assert_ne!(
                edge,
                pixel(&unfocused, x, border_y),
                "{case}: a static border is not a focus indication"
            );
            assert_eq!(inner, pixel(&unfocused, x, inner_y));
            assert_eq!(outer, pixel(&unfocused, x, outer_y));

            if let Some(directory) = &capture_directory {
                for (status, pixels) in [("focused", &focused), ("unfocused", &unfocused)] {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(directory.join(format!(
                            "sync-create-{case}-filled-{status}-560x480-1x.rgba"
                        )))
                        .expect("edge-accent capture must be fresh and owned by this run")
                        .write_all(pixels)
                        .expect("write the actual edge-accent RGBA pixels");
                }
            }
        }
    }

    fn focus_test_renderer() -> iced::Renderer {
        futures::executor::block_on(<iced::Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("the existing CPU renderer supports headless widget tests")
    }

    fn test_ui<'a>(
        state: &'a State,
        cache: iced_runtime::user_interface::Cache,
        renderer: &mut iced::Renderer,
    ) -> TestUi<'a> {
        TestUi::build(view(state), Size::new(state.width, 760.0), cache, renderer)
    }

    pub(super) fn apply_focus_task(ui: &mut TestUi<'_>, renderer: &iced::Renderer, task: Task<Message>) {
        use futures::FutureExt;
        use iced::advanced::widget::operation::Outcome;
        let expected_actions = task.units();
        assert!(expected_actions > 0, "a widget operation is required");
        let mut stream =
            iced_runtime::task::into_stream(task).expect("a widget operation is required");
        let mut actions = 0;
        while let Some(action) = stream
            .next()
            .now_or_never()
            .expect("focus must not await external work")
        {
            let iced_runtime::Action::Widget(mut operation) = action else {
                panic!("focus must only emit widget operations");
            };
            actions += 1;
            loop {
                ui.operate(renderer, operation.as_mut());
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    Outcome::None | Outcome::Some(()) => break,
                }
            }
        }
        assert_eq!(actions, expected_actions);
    }

    fn focused_ids(
        ui: &mut TestUi<'_>,
        renderer: &iced::Renderer,
    ) -> Vec<iced::advanced::widget::Id> {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Focusable;
        #[derive(Default)]
        struct FocusProbe(Vec<Id>);
        impl Operation for FocusProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.0.push(id.clone());
                }
            }
        }
        let mut probe = FocusProbe::default();
        ui.operate(renderer, &mut probe);
        probe.0
    }

    fn press_enter(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer) -> Vec<Message> {
        use iced::keyboard::{self, key};
        let event = iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key::Named::Enter),
            modified_key: keyboard::Key::Named(key::Named::Enter),
            physical_key: key::Physical::Code(key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        let _ = ui.update(
            &[event],
            mouse::Cursor::Unavailable,
            renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        messages
    }

    #[test]
    fn ordinary_shell_keeps_review_and_feedback_independent_of_pending_attention() {
        use iced::advanced::widget::{Id, operation::{Focusable, Scrollable}};
        use iced_runtime::user_interface::Cache;

        #[derive(Default)]
        struct Seen {
            controls: Vec<(Id, Rectangle)>,
            scrolls: Vec<(Id, Rectangle, Rectangle, Vector)>,
            attention: usize,
        }
        impl Operation for Seen {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn text(&mut self, _: Option<&Id>, _: Rectangle, label: &str) {
                self.attention += usize::from(label == "Pending setup needs attention");
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id { self.controls.push((id.clone(), bounds)); }
            }
            fn scrollable(&mut self, id: Option<&Id>, bounds: Rectangle, content: Rectangle,
                          translation: Vector, _: &mut dyn Scrollable) {
                if let Some(id) = id { self.scrolls.push((id.clone(), bounds, content, translation)); }
            }
        }
        impl Seen {
            fn read(ui: &mut TestUi<'_>, r: &iced::Renderer) -> Self {
                let mut seen = Self::default();
                ui.operate(r, &mut seen);
                seen
            }
            fn bounds(&self, id: &Id) -> Rectangle {
                let mut matches = self.controls.iter().filter(|(key, _)| key == id);
                let bounds = matches.next().expect("mounted control").1;
                assert!(matches.next().is_none() && bounds.width > 0.0 && bounds.height > 0.0);
                bounds
            }
            fn y(&self, id: &Id) -> f32 {
                let mut matches = self.scrolls.iter().filter(|(key, ..)| key == id);
                let (_, view, content, offset) = matches.next().expect("mounted scrollable");
                assert!(matches.next().is_none() && content.height > view.height && view.height > 0.0);
                offset.y
            }
        }
        fn step(state: &mut State, cache: Cache, r: &mut iced::Renderer, size: Size,
                message: Message) -> Cache {
            let task = update(state, message);
            let mut ui = TestUi::build(view(state), size, cache, r);
            if task.units() > 0 { apply_focus_task(&mut ui, r, task); }
            let cache = ui.into_cache();
            settle_foreground_error(state, cache, r, size)
        }

        let (mut state, load) = boot();
        drop(load);
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets[0].account_id = None;
        loaded.sets[0].local_root = PathBuf::from("review-component/".repeat(96));
        let review = AccountConfirmation { set: loaded.sets[0].clone(), account_id: "account-a".into() };
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        let (wide, size) = (Size::new(1180.0, 480.0), Size::new(560.0, 480.0));
        let mut r = focus_test_renderer();
        let cache = step(&mut state, Cache::default(), &mut r, wide, Message::ReviewAccount(review.clone()));
        let cache = step(&mut state, cache, &mut r, size, Message::Resized(size.width));
        pending::observe(&mut state, Err("saved setup unreadable".into()));
        let cache = step(&mut state, cache, &mut r, size,
            Message::FolderOpened("folder".into(), Err("diagnostic line\n".repeat(32))));
        let mut ui = TestUi::build(view(&state), size, cache, &mut r);
        let error = state.action_error.as_ref().unwrap().clone();
        let generation = state.action_error_generation;
        let feedback = Id::from(action_error_scroll_id(generation));
        let details = Id::from("sync-account-details");
        let cancel = Id::from("sync-account-cancel");
        let down = Id::from(format!("sync-error-down:{error}"));
        let pending = Id::from("sync-pending-open");
        let confirm = Id::from(confirmation_control_id(&review));
        let dismiss = Id::from(format!("sync-dismiss-error:{error}"));
        let fixed = |s: &Seen| [&pending, &cancel, &confirm, &down, &dismiss].map(|id| s.bounds(id));
        let before = Seen::read(&mut ui, &r);
        assert_eq!(before.attention, 1);
        assert_eq!(focused_ids(&mut ui, &r), [cancel.clone()]);
        let bounds = fixed(&before);
        assert!(bounds.iter().all(|b| b.x >= 0.0 && b.y >= 0.0 &&
            b.x + b.width <= size.width + 0.5 && b.y + b.height <= size.height + 0.5));
        let page = key_event(keyboard::tests::page_key(true, iced::keyboard::Modifiers::empty()),
                             iced::event::Status::Ignored, iced::window::Id::unique()).unwrap();
        assert!(matches!(page, Message::PageConfirmation(true)));
        let cache = ui.into_cache();
        let cache = step(&mut state, cache, &mut r, size, page);
        let mut ui = TestUi::build(view(&state), size, cache, &mut r);
        let paged = Seen::read(&mut ui, &r);
        assert!(paged.y(&details) > before.y(&details));
        assert_eq!(paged.y(&feedback), before.y(&feedback));
        assert_eq!(fixed(&paged), bounds);
        assert_eq!(focused_ids(&mut ui, &r).as_slice(), std::slice::from_ref(&cancel));

        apply_focus_task(&mut ui, &r, keyboard::focus(down.clone()));
        let mut messages = press_enter(&mut ui, &mut r);
        assert!(matches!(messages.as_slice(), [Message::ScrollActionError(s, true, g)]
                         if s == &error && *g == generation));
        let cache = ui.into_cache();
        let cache = step(&mut state, cache, &mut r, size, messages.pop().unwrap());
        let mut ui = TestUi::build(view(&state), size, cache, &mut r);
        let scrolled = Seen::read(&mut ui, &r);
        assert!(scrolled.y(&feedback) > paged.y(&feedback));
        assert_eq!(scrolled.y(&details), paged.y(&details));
        assert_eq!(fixed(&scrolled), bounds);
        assert_eq!(focused_ids(&mut ui, &r), [down]);

        apply_focus_task(&mut ui, &r, keyboard::focus("sync-refresh"));
        assert_eq!(focused_ids(&mut ui, &r), [Id::from("sync-refresh")]);
        let cache = ui.into_cache();
        pending::observe(&mut state, Ok(Vec::new()));
        let cache = settle_foreground_error(&mut state, cache, &mut r, size);
        let mut ui = TestUi::build(view(&state), size, cache, &mut r);
        let cleared = Seen::read(&mut ui, &r);
        assert_eq!(cleared.attention, 0);
        assert!(!cleared.controls.iter().any(|(id, _)| id == &pending));
        assert_eq!(focused_ids(&mut ui, &r), [Id::from("sync-refresh")]);
        assert_eq!(cleared.y(&feedback), scrolled.y(&feedback));
        assert_eq!(state.account_review.as_ref(), Some(&review));
        apply_focus_task(&mut ui, &r, keyboard::focus(dismiss.clone()));
        let mut messages = press_enter(&mut ui, &mut r);
        assert!(matches!(messages.as_slice(), [Message::DismissActionError(s, g)]
                         if s == &error && *g == generation));
        let cache = ui.into_cache();
        let cache = step(&mut state, cache, &mut r, size, messages.pop().unwrap());
        let mut ui = TestUi::build(view(&state), size, cache, &mut r);
        let ended = Seen::read(&mut ui, &r);
        assert!(!ended.controls.iter().any(|(id, _)| id == &dismiss));
        assert_eq!(ended.attention, 0);
        ended.bounds(&confirm);
        assert!(state.action_error.is_none() && state.account_review.as_ref() == Some(&review));
        assert!(!pending::active(&state) && !state.busy && state.confirming_account.is_none());
    }

    #[test]
    fn startup_header_uses_actual_width_before_resize_message() {
        use iced::advanced::widget::Id;

        #[derive(Default)]
        struct HeaderBounds {
            status: Option<Rectangle>,
            checking_button: Option<Rectangle>,
            last_container: Option<Rectangle>,
        }

        impl Operation for HeaderBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn container(&mut self, _: Option<&Id>, bounds: Rectangle) {
                self.last_container = Some(bounds);
            }

            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, label: &str) {
                if label == "Checking Centeral…" {
                    // The header precedes the empty-page title in traversal.
                    self.status.get_or_insert(bounds);
                } else if label == "Checking…" {
                    // The stock Button reports its bounds before visiting its label.
                    let button = self.last_container.expect("toolbar button bounds");
                    assert!(self.checking_button.replace(button).is_none());
                }
            }
        }

        fn assert_header(
            ui: &mut TestUi<'_>,
            renderer: &iced::Renderer,
            width: f32,
            stacked: bool,
        ) {
            let mut probe = HeaderBounds::default();
            ui.operate(renderer, &mut probe);
            let status = probe.status.expect("startup status in the live header");
            let button = probe.checking_button.expect("first startup toolbar button");
            if stacked {
                assert!(
                    status.y + status.height < button.y,
                    "at {width}px the startup status must be above the first toolbar button: status={status:?}, button={button:?}",
                );
            } else {
                assert!(
                    status.y < button.y + button.height
                        && button.y < status.y + status.height
                        && status.x + status.width < button.x,
                    "at {width}px the startup status and first toolbar button must share a non-overlapping row: status={status:?}, button={button:?}",
                );
            }
            for bounds in [status, button] {
                assert!(bounds.width > 0.0 && bounds.height > 0.0);
                assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5);
            }
        }

        let (mut state, initial_load) = boot();
        drop(initial_load);
        assert!(state.discovering && state.busy);
        assert_eq!(state.width, 1180.0);
        let mut renderer = focus_test_renderer();

        // Give the first Ready view its actual client size without sending a resize.
        let mut ui = TestUi::build(
            view(&state),
            Size::new(560.0, 480.0),
            Default::default(),
            &mut renderer,
        );
        assert_header(&mut ui, &renderer, 560.0, true);
        for (width, stacked) in [(520.0, true), (849.0, true), (850.0, false)] {
            ui = ui.relayout(Size::new(width, 480.0), &mut renderer);
            assert_header(&mut ui, &renderer, width, stacked);
        }
        let cache = ui.into_cache();
        assert_eq!(state.width, 1180.0, "layout needs no resize message");

        // Settle discovery with the existing local fixture, then focus one control.
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets.clear();
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        assert!(!state.busy && !state.discovering);
        let mut ui = TestUi::build(
            view(&state),
            Size::new(850.0, 480.0),
            cache,
            &mut renderer,
        );
        let refresh = Id::new("sync-refresh");
        apply_focus_task(&mut ui, &renderer, keyboard::focus(refresh.clone()));
        assert_eq!(focused_ids(&mut ui, &renderer), std::slice::from_ref(&refresh));
        for width in [849.0, 850.0, 560.0, 520.0] {
            let size = Size::new(width, 480.0);
            // Native layout can arrive first. The later reducer message reveals
            // the existing focus owner and must not have to restore it.
            ui = ui.relayout(size, &mut renderer);
            assert_eq!(focused_ids(&mut ui, &renderer), std::slice::from_ref(&refresh));
            let cache = ui.into_cache();
            let reveal = update(&mut state, Message::Resized(width));
            ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, reveal);
            assert_eq!(focused_ids(&mut ui, &renderer), std::slice::from_ref(&refresh));
        }
        assert!(matches!(
            press_enter(&mut ui, &mut renderer).as_slice(),
            [Message::Refresh]
        ));
    }

    #[test]
    fn mounted_browse_selects_exact_saved_rows_and_revalidates_account_review() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};
        use iced_runtime::user_interface::Cache;

        #[derive(Default)]
        struct Mount {
            scrolls: Vec<(Id, Rectangle)>,
            controls: Vec<(Id, Rectangle)>,
            texts: Vec<(Rectangle, String)>,
        }

        impl Operation for Mount {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                _: Vector,
                _: &mut dyn Scrollable,
            ) {
                if let Some(id) = id {
                    self.scrolls.push((id.clone(), bounds));
                }
            }

            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push((id.clone(), bounds));
                }
            }

            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.texts.push((bounds, value.to_owned()));
            }
        }

        impl Mount {
            fn scroll(&self, id: Id) -> Option<Rectangle> {
                let mut matching = self.scrolls.iter().filter(|(key, _)| *key == id);
                let bounds = matching.next().map(|(_, bounds)| *bounds);
                assert!(matching.next().is_none(), "one viewport per identity: {id:?}");
                bounds
            }

            fn control(&self, id: &Id) -> Option<Rectangle> {
                let mut matches = self.controls.iter().filter(|(key, _)| key == id);
                let result = matches.next().map(|(_, bounds)| *bounds);
                assert!(matches.next().is_none());
                result
            }

            fn contains_text(&self, pane: Rectangle, value: &str) -> bool {
                self.texts.iter().any(|(bounds, text)| {
                    text == value && bounds.x >= pane.x && bounds.x < pane.x + pane.width && bounds.y >= pane.y
                        && bounds.y < pane.y + pane.height
                })
            }
        }

        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Mount {
            let mut mounted = Mount::default();
            ui.operate(renderer, &mut mounted);
            mounted
        }

        fn mounted<'a>(
            state: &'a State,
            width: f32,
            cache: Cache,
            renderer: &mut iced::Renderer,
        ) -> TestUi<'a> {
            TestUi::build(view(state), Size::new(width, 700.0), cache, renderer)
        }

        fn activate(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer, id: Id) -> Message {
            apply_focus_task(ui, renderer, keyboard::focus(id.clone()));
            assert_eq!(focused_ids(ui, renderer), [id]);
            let [message]: [Message; 1] = press_enter(ui, renderer).try_into().expect("one real control message");
            message
        }

        fn observe(state: &mut State, account: &str, saved: &SyncSet, legacy: &SyncSet) {
            let available = state.available.clone();
            drop(update(state, Message::Loaded(Ok(Loaded {
                pending: Ok(Vec::new()),
                account_id: Some(account.into()),
                sets: vec![saved.clone(), legacy.clone()],
                groups: vec![],
                available,
                online: true,
                error: None,
            }))));
        }

        let saved = saved_space("same-caption-a", "Shared caption", "first/saved-folder");
        let mut legacy = saved_space("same-caption-b", "Shared caption", "second/legacy-folder");
        legacy.account_id = None;
        let mut replacement = legacy.clone();
        replacement.local_root = "second/replacement-folder".into();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            legacy.local_root = std::ffi::OsString::from_vec(b"second/legacy-\xff".to_vec()).into();
            replacement.local_root = std::ffi::OsString::from_vec(b"second/legacy-\xfe".to_vec()).into();
            assert_eq!(
                legacy.local_root.to_string_lossy(),
                replacement.local_root.to_string_lossy(),
            );
        }
        let detail_id = |set: &SyncSet| {
            Id::from(format!(
                "sync-folder-details:{:?}:{:?}:{:?}",
                set.account_id, set.id, set.local_root.as_os_str().as_encoded_bytes()
            ))
        };
        assert_ne!(detail_id(&legacy), detail_id(&replacement));
        let saved_row = Id::new("centeralsync-control-2:same-caption-a");
        let legacy_row = Id::new("centeralsync-control-2:same-caption-b");
        let offer_row = Id::new("centeralsync-control-3:account-a:mounted-offer");
        let sidebar_id = Id::new("sync-sidebar-scroll");
        let account_details = Id::new("sync-account-details");
        let review_entry = Id::new("sync-review-account:same-caption-b:account-a");
        let cancel = Id::new("sync-account-cancel");

        let (mut state, startup) = boot();
        drop(startup);
        state.available = vec![available_space("account-a", "mounted-offer")];
        observe(&mut state, "account-a", &saved, &legacy);
        let mut renderer = focus_test_renderer();
        let mut cache = Cache::default();

        for (width, compact, stale_width) in [(849.0, true, 1180.0), (850.0, false, 520.0)] {
            // Exactly 809 / 810 inside the canvas; the reducer's last width says the opposite.
            state.width = stale_width;
            let mut ui = mounted(&state, width, cache, &mut renderer);
            for (row, set, other) in [(&saved_row, &saved, &legacy), (&legacy_row, &legacy, &saved)] {
                let message = if compact {
                    activate(&mut ui, &mut renderer, row.clone())
                } else {
                    let before = inspect(&mut ui, &renderer);
                    let p = before.control(row).expect("keyed saved row").center();
                    assert!(before.scroll(sidebar_id.clone()).unwrap().contains(p));
                    let mut actions = Vec::new();
                    let _ = ui.update(&[
                        iced::Event::Mouse(mouse::Event::CursorMoved { position: p }),
                        iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ], mouse::Cursor::Available(p), &mut renderer,
                        &mut iced::advanced::clipboard::Null, &mut actions);
                    let [action]: [Message; 1] = actions.try_into().expect("one stock pointer activation");
                    action
                };
                assert!(matches!(&message, Message::Select(id) if id == &set.id));
                let cache = ui.into_cache();
                drop(update(&mut state, message));
                assert_eq!(selected_set(&state), Some(set));
                ui = mounted(&state, width, cache, &mut renderer);

                let shown = inspect(&mut ui, &renderer);
                let sidebar = shown.scroll(sidebar_id.clone()).expect("real sidebar viewport");
                let detail = shown.scroll(detail_id(set)).expect("exact selected folder viewport");
                assert!(shown.scroll(detail_id(other)).is_none());
                assert!(shown.contains_text(detail, &set.name));
                assert!(shown.contains_text(detail, set.local_root.to_string_lossy().as_ref()));
                if compact {
                    assert!(sidebar.y + sidebar.height < detail.y);
                } else {
                    assert!(sidebar.x + sidebar.width < detail.x);
                    assert!(sidebar.y < detail.y + detail.height && detail.y < sidebar.y + sidebar.height);
                }
            }

            let entry = activate(&mut ui, &mut renderer, review_entry.clone());
            let Message::ReviewAccount(review) = &entry else { panic!("{entry:?}") };
            assert_eq!(review.set, legacy);
            assert_eq!(review.account_id, "account-a");
            let browse_cache = ui.into_cache();
            let focus = update(&mut state, entry.clone());
            assert_eq!(state.account_review.as_ref(), Some(review));
            let mut ui = mounted(&state, width, browse_cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [cancel.clone()]);
            let shown = inspect(&mut ui, &renderer);
            let review_pane = shown.scroll(account_details.clone()).expect("real account review viewport");
            assert!(shown.contains_text(review_pane, "Confirm account for this folder"));
            assert!(shown.scroll(detail_id(&legacy)).is_none());
            assert_eq!(shown.scroll(sidebar_id.clone()).is_some(), !compact);
            for id in [&saved_row, &legacy_row, &offer_row] {
                assert_eq!(shown.control(id).is_some(), !compact, "sidebar control {id:?}");
            }

            let confirm = Id::from(confirmation_control_id(review));
            let queued = activate(&mut ui, &mut renderer, confirm.clone());
            assert!(matches!(&queued, Message::ConfirmAccount(snapshot) if snapshot == review));
            let mut review_cache = ui.into_cache();
            for (account, current) in [("account-a", &replacement), ("account-b", &legacy)] {
                // Same saved ID, independently replace the path and switch the current account.
                observe(&mut state, account, &saved, current);
                assert_eq!(selected_set(&state), Some(current));
                let generation = state.form_generation;
                assert_eq!(update(&mut state, entry.clone()).units(), 0);
                assert_eq!(update(&mut state, queued.clone()).units(), 0);
                assert_eq!(state.form_generation, generation);
                assert_eq!(state.account_review.as_ref(), Some(review));
                assert!(!state.busy && state.confirming_account.is_none());
                let mut stale = mounted(&state, width, review_cache, &mut renderer);
                assert!(inspect(&mut stale, &renderer).control(&confirm).is_none());
                review_cache = stale.into_cache();
            }

            // A fresh matching observation makes the original entry eligible again.
            observe(&mut state, "account-a", &saved, &legacy);
            let mut ui = mounted(&state, width, review_cache, &mut renderer);
            let message = activate(&mut ui, &mut renderer, cancel.clone());
            assert!(matches!(message, Message::CancelAdd));
            let returned = ui.into_cache();
            let focus = update(&mut state, message);
            assert!(state.account_review.is_none() && !state.creating);
            assert_eq!(selected_set(&state), Some(&legacy));
            let mut ui = mounted(&state, width, returned, &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [review_entry.clone()]);
            let shown = inspect(&mut ui, &renderer);
            assert!(shown.scroll(account_details.clone()).is_none());
            assert!(shown.scroll(detail_id(&legacy)).is_some());
            // Withdraw the *original configuration* with the same account, name and ID.
            let second_entry = activate(&mut ui, &mut renderer, review_entry.clone());
            let browse_cache = ui.into_cache();
            drop(update(&mut state, second_entry.clone()));
            observe(&mut state, "account-a", &saved, &replacement);
            let mut stale = mounted(&state, width, browse_cache, &mut renderer);
            let leave = activate(&mut stale, &mut renderer, cancel.clone());
            assert!(matches!(leave, Message::CancelAdd));
            let returned = stale.into_cache();
            let focus = update(&mut state, leave);
            assert!(state.account_review.is_none());
            let mut ui = mounted(&state, width, returned, &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("centeralsync-control-1:")]);
            assert!(inspect(&mut ui, &renderer).scroll(detail_id(&replacement)).is_some());
            cache = ui.into_cache();
            assert_eq!(update(&mut state, second_entry).units(), 0);
            assert!(state.account_review.is_none() && !state.busy);
            observe(&mut state, "account-a", &saved, &legacy);
        }
    }

    #[test]
    fn offers_only_browse_keeps_the_empty_detail_and_scopes_attach_to_the_current_account() {
        use iced::advanced::widget::{Id, operation::Scrollable};

        #[derive(Default)]
        struct Seen { list: Option<Rectangle>, empty: usize, offered: usize }
        impl Operation for Seen {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
                if id == Some(&Id::new("sync-sidebar")) { assert!(self.list.replace(bounds).is_none()); }
            }
            fn text(&mut self, _: Option<&Id>, _: Rectangle, value: &str) {
                if value == "AVAILABLE" { self.offered += 1; }
            }
            fn scrollable(&mut self, id: Option<&Id>, _: Rectangle, _: Rectangle,
                          _: Vector, _: &mut dyn Scrollable) {
                if id == Some(&Id::new("sync-empty-details")) { self.empty += 1; }
            }
        }
        let mut state = responsive_empty_state(Instant::now());
        state.online = true;
        state.account_id = Some("account-a".into());
        state.available.clear();
        state.notice = None;
        let mut renderer = focus_test_renderer();
        let mut cache = iced_runtime::user_interface::Cache::default();
        // The state.width does NOT select main_body's layout. The responsive child
        // receives the actual 20px-inset canvas.
        state.width = 1200.0;
        for (width, offer) in [(849.0, false), (849.0, true), (850.0, true), (850.0, false)] {
            let row = available_space("account-a", "offer");
            state.available = if offer { vec![row.clone()] } else { vec![] };
            let mut ui = TestUi::build(view(&state), Size::new(width, 760.0), cache, &mut renderer);
            let mut seen = Seen::default();
            ui.operate(&renderer, &mut seen);
            assert_eq!(seen.empty, 1, "available rows are not a selected saved folder");
            assert_eq!(seen.offered, if offer { 1 } else { 0 });
            if offer {
                let bounds = seen.list.expect("available-only sidebar");
                if width < 850.0 { assert!((bounds.height - 120.0).abs() < 1.0); }
                else { assert!((bounds.width - 300.0).abs() < 1.0); }
                apply_focus_task(&mut ui, &renderer, keyboard::focus("centeralsync-control-3:account-a:offer"));
                let emitted = press_enter(&mut ui, &mut renderer);
                assert!(matches!(emitted.as_slice(), [Message::Attach(a)] if a == &row));
                cache = ui.into_cache();
                state.account_id = Some("account-b".into());
                for message in emitted { drop(update(&mut state, message)); }
                assert!(!state.creating && state.pending_attach.is_none());
                state.account_id = Some("account-a".into());
                state.notice = None;
            } else {
                assert!(seen.list.is_none(), "no hidden sidebar when both sets are empty");
                apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-empty-primary:add"));
                assert!(matches!(press_enter(&mut ui, &mut renderer).as_slice(), [Message::Add]));
                cache = ui.into_cache();
            }
        }
    }

    #[test]
    fn loaded_folder_panes_use_actual_width_before_resize_message() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;

        struct PaneBounds {
            detail_id: Id,
            sidebar: Option<Rectangle>,
            detail: Option<Rectangle>,
        }

        impl Operation for PaneBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
                if id == Some(&Id::new("sync-sidebar")) {
                    self.sidebar = Some(bounds);
                }
            }

            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                _: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&self.detail_id) {
                    self.detail = Some(bounds);
                }
            }
        }

        let (mut state, initial_load) = boot();
        drop(initial_load);
        let loaded = existing_space_outcome().loaded;
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        assert_eq!(state.width, 1180.0);
        let folder = selected_set(&state).expect("the loaded folder is selected");
        let detail_id = Id::from(folder_detail_scroll_id(folder));
        let row_id = Id::from(format!("centeralsync-control-2:{}", folder.id));
        let mut renderer = focus_test_renderer();
        let mut ui = TestUi::build(
            view(&state),
            Size::new(520.0, 480.0),
            Default::default(),
            &mut renderer,
        );
        apply_focus_task(&mut ui, &renderer, keyboard::focus(row_id.clone()));

        // Measure the visible panes before any resize message reaches the reducer.
        let check_panes = |ui: &mut TestUi<'_>, renderer: &iced::Renderer, width, stacked| {
            let mut probe = PaneBounds {
                detail_id: detail_id.clone(),
                sidebar: None,
                detail: None,
            };
            ui.operate(renderer, &mut probe);
            let sidebar = probe.sidebar.expect("folder sidebar container");
            let detail = probe.detail.expect("selected folder detail viewport");
            for pane in [sidebar, detail] {
                assert!(pane.width > 0.0 && pane.height > 0.0);
                assert!(pane.x >= 0.0 && pane.x + pane.width <= width + 0.5);
                assert!(pane.y >= 0.0 && pane.y + pane.height <= 480.5);
            }
            if stacked {
                assert!(
                    sidebar.y + sidebar.height < detail.y,
                    "{sidebar:?} {detail:?}"
                );
                assert!(sidebar.width > width * 0.75 && detail.width > width * 0.75);
            } else {
                assert!(
                    sidebar.x + sidebar.width < detail.x,
                    "{sidebar:?} {detail:?}"
                );
                assert!(
                    sidebar.y < detail.y + detail.height && detail.y < sidebar.y + sidebar.height
                );
                assert!(detail.width > sidebar.width);
            }
            assert_eq!(focused_ids(ui, renderer), std::slice::from_ref(&row_id));
        };
        check_panes(&mut ui, &renderer, 520.0, true);
        for (width, stacked) in [(560.0, true), (849.0, true), (850.0, false), (520.0, true)] {
            ui = ui.relayout(Size::new(width, 480.0), &mut renderer);
            check_panes(&mut ui, &renderer, width, stacked);
        }
    }

    #[test]
    fn name_input_keeps_complete_composed_key_text() {
        use iced::advanced::widget::{Id, operation};
        use iced::keyboard::{self as keys, key};

        let mut renderer = focus_test_renderer();
        for (logical, text, modifiers, after_backspace) in [
            ("b", "^b", keys::Modifiers::empty(), "^"),
            ("B", "^B", keys::Modifiers::SHIFT, "^"),
            ("e\u{301}", "e\u{301}", keys::Modifiers::empty(), ""),
            ("👩‍💻", "👩‍💻", keys::Modifiers::empty(), ""),
        ] {
            let mut state = responsive_empty_state(Instant::now());
            let focus = update(&mut state, Message::Add);
            state.draft_name = "replace me".into();
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            ui.operate(
                &renderer,
                &mut operation::text_input::select_all::<()>(Id::new("sync-name")),
            );
            let events = [
                iced::Event::Keyboard(keys::Event::ModifiersChanged(modifiers)),
                iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: keys::Key::Character(logical.into()),
                    modified_key: keys::Key::Character(logical.into()),
                    physical_key: key::Physical::Code(key::Code::KeyB),
                    location: keys::Location::Standard,
                    modifiers,
                    text: Some(text.into()),
                    repeat: false,
                }),
            ];
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &events,
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert_eq!(statuses[1], iced::event::Status::Captured);
            assert!(
                matches!(messages.as_slice(), [Message::DraftName(value)] if value == text),
                "one key event must preserve all produced text {text:?}: {messages:?}"
            );
            let cache = ui.into_cache();
            drop(update(&mut state, messages.remove(0)));
            let mut ui = test_ui(&state, cache, &mut renderer);
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    iced::Event::Keyboard(keys::Event::ModifiersChanged(keys::Modifiers::empty())),
                    iced::Event::Keyboard(keys::Event::KeyPressed {
                        key: keys::Key::Named(key::Named::Backspace),
                        modified_key: keys::Key::Named(key::Named::Backspace),
                        physical_key: key::Physical::Code(key::Code::Backspace),
                        location: keys::Location::Standard,
                        modifiers: keys::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    }),
                ],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(messages.as_slice(), [Message::DraftName(value)] if value == after_backspace),
                "Backspace must remove the final complete grapheme: {messages:?}"
            );
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        }
    }

    #[test]
    fn chooser_cancel_preserves_selected_name_for_unassisted_typing() {
        use iced::advanced::clipboard::{Clipboard, Kind};
        use iced::advanced::widget::Id;
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct LocalClipboard(Option<String>);
        impl Clipboard for LocalClipboard {
            fn read(&self, kind: Kind) -> Option<String> {
                (kind == Kind::Standard).then(|| self.0.clone()).flatten()
            }
            fn write(&mut self, kind: Kind, contents: String) {
                assert_eq!(kind, Kind::Standard);
                self.0 = Some(contents);
            }
        }
        fn tap(
            ui: &mut TestUi<'_>,
            renderer: &mut iced::Renderer,
            clipboard: &mut LocalClipboard,
            key: keys::Key,
            code: key::Code,
            modifiers: keys::Modifiers,
            text: Option<&str>,
        ) -> Vec<Message> {
            let events = [
                iced::Event::Keyboard(keys::Event::ModifiersChanged(modifiers)),
                iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key.clone(),
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                    text: text.map(Into::into),
                    repeat: false,
                }),
                iced::Event::Keyboard(keys::Event::KeyReleased {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                }),
                iced::Event::Keyboard(keys::Event::ModifiersChanged(keys::Modifiers::empty())),
            ];
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &events,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                &mut messages,
            );
            assert_eq!(statuses[1], iced::event::Status::Captured);
            messages
        }

        let mut renderer = focus_test_renderer();
        let mut state = responsive_empty_state(Instant::now());
        state.width = 560.0;
        let size = Size::new(560.0, 480.0);
        let focus = update(&mut state, Message::Add);
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert!(state.sets.is_empty() && state.draft_path.is_none());
        let original_mode = state.draft_mode;
        let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
        apply_focus_task(&mut ui, &renderer, focus);
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let mut clipboard = LocalClipboard::default();
        // Seed through the actual editor, not a draft/cursor assignment.
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            &[iced::Event::InputMethod(
                iced::advanced::input_method::Event::Commit("alpha omega".into()),
            )],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert_eq!(statuses, [iced::event::Status::Captured]);
        assert!(
            matches!(messages.as_slice(), [Message::DraftName(name)] if name == "alpha omega")
        );
        let cache = ui.into_cache();
        let typed = update(&mut state, messages.remove(0));
        assert_eq!(typed.units(), 0);
        drop(typed);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        for (character, code) in [("a", key::Code::KeyA), ("c", key::Code::KeyC)] {
            assert!(tap(
                &mut ui,
                &mut renderer,
                &mut clipboard,
                keys::Key::Character(character.into()),
                code,
                keys::Modifiers::COMMAND,
                None,
            )
            .is_empty());
        }
        // Ctrl+C observes the actual Ctrl+A selection without changing it.
        assert_eq!(clipboard.0.as_deref(), Some("alpha omega"));
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let mut messages = tap(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            keys::Key::Named(key::Named::Enter),
            key::Code::Enter,
            keys::Modifiers::empty(),
            None,
        );
        assert!(matches!(messages.as_slice(), [Message::ChooseFolder]));
        let cache = ui.into_cache();
        let previous_generation = state.form_generation;
        // Never poll the native chooser future or deliver a selected folder.
        drop(update(&mut state, messages.remove(0)));
        let generation = state.form_generation;
        assert_ne!(generation, previous_generation);
        assert!(state.busy && state.creating);
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Choosing(generation))
        );
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[iced::Event::Window(iced::window::Event::Unfocused)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert!(messages.is_empty());
        assert!(focused_ids(&mut ui, &renderer).is_empty());
        let cache = ui.into_cache();
        let stale = update(&mut state, Message::FolderChosen(previous_generation, None));
        assert_eq!(stale.units(), 0);
        drop(stale);
        assert!(state.busy);
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Choosing(generation))
        );

        let focus = update(&mut state, Message::FolderChosen(generation, None));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert_eq!(state.draft_name, "alpha omega");
        assert_eq!(state.draft_mode, original_mode);
        assert!(state.draft_path.is_none() && state.sets.is_empty());
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        let _ = ui.update(
            &[iced::Event::Window(iced::window::Event::Focused)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert!(messages.is_empty());
        // Only the cancellation reducer's operation may restore focus.
        apply_focus_task(&mut ui, &renderer, focus);
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let messages = tap(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            keys::Key::Character("Z".into()),
            key::Code::KeyZ,
            keys::Modifiers::SHIFT,
            Some("Z"),
        );
        assert!(
            matches!(messages.as_slice(), [Message::DraftName(name)] if name == "Z"),
            "Chooser Cancel must preserve the selected Name range for unassisted replacement; got {messages:?}"
        );
        // Inspect the actual text edit only; no save or further action runs.
    }

    #[test]
    fn chooser_cancel_preserves_name_caret_and_directed_ranges() {
        use iced::advanced::clipboard::{Clipboard, Kind};
        use iced::advanced::widget::Id;
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct LocalClipboard(Option<String>);
        impl Clipboard for LocalClipboard {
            fn read(&self, kind: Kind) -> Option<String> {
                (kind == Kind::Standard).then(|| self.0.clone()).flatten()
            }
            fn write(&mut self, kind: Kind, contents: String) {
                assert_eq!(kind, Kind::Standard);
                self.0 = Some(contents);
            }
        }
        fn tap(
            ui: &mut TestUi<'_>,
            renderer: &mut iced::Renderer,
            clipboard: &mut LocalClipboard,
            key: keys::Key,
            code: key::Code,
            modifiers: keys::Modifiers,
            text: Option<&str>,
        ) -> Vec<Message> {
            let events = [
                iced::Event::Keyboard(keys::Event::ModifiersChanged(modifiers)),
                iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key.clone(),
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                    text: text.map(Into::into),
                    repeat: false,
                }),
                iced::Event::Keyboard(keys::Event::KeyReleased {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                }),
                iced::Event::Keyboard(keys::Event::ModifiersChanged(keys::Modifiers::empty())),
            ];
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &events,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                &mut messages,
            );
            assert_eq!(statuses[1], iced::event::Status::Captured);
            messages
        }

        for (case, caret_from_start, selection_steps, expected) in [
            ("end caret", None, 0_i32, "alpha omegaZ"),
            ("interior caret", Some(2), 0, "alZpha omega"),
            ("forward range", Some(2), 3, "alZomega"),
            ("reversed range", Some(5), -3, "alpZ omega"),
        ] {
            let mut renderer = focus_test_renderer();
            let mut state = responsive_empty_state(Instant::now());
            state.width = 560.0;
            let size = Size::new(560.0, 480.0);
            let focus = update(&mut state, Message::Add);
            assert!(state.creating && !state.busy && state.form_operation.is_none());
            assert!(state.sets.is_empty() && state.draft_path.is_none());
            let original_mode = state.draft_mode;
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            let mut clipboard = LocalClipboard::default();
            // Seed through the actual editor, not a draft/cursor assignment.
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &[iced::Event::InputMethod(
                    iced::advanced::input_method::Event::Commit("alpha omega".into()),
                )],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard,
                &mut messages,
            );
            assert_eq!(statuses, [iced::event::Status::Captured]);
            assert!(
                matches!(messages.as_slice(), [Message::DraftName(name)] if name == "alpha omega")
            );
            let cache = ui.into_cache();
            let typed = update(&mut state, messages.remove(0));
            assert_eq!(typed.units(), 0);
            drop(typed);
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            if let Some(index) = caret_from_start {
                assert!(tap(
                    &mut ui, &mut renderer, &mut clipboard,
                    keys::Key::Named(key::Named::Home), key::Code::Home,
                    keys::Modifiers::empty(), None,
                ).is_empty());
                for _ in 0..index {
                    assert!(tap(
                        &mut ui, &mut renderer, &mut clipboard,
                        keys::Key::Named(key::Named::ArrowRight), key::Code::ArrowRight,
                        keys::Modifiers::empty(), None,
                    ).is_empty());
                }
            }
            for _ in 0..selection_steps.unsigned_abs() {
                let (key, code) = if selection_steps > 0 {
                    (key::Named::ArrowRight, key::Code::ArrowRight)
                } else {
                    (key::Named::ArrowLeft, key::Code::ArrowLeft)
                };
                assert!(tap(
                    &mut ui, &mut renderer, &mut clipboard,
                    keys::Key::Named(key), code, keys::Modifiers::SHIFT, None,
                ).is_empty());
            }
            if selection_steps != 0 {
                assert!(tap(
                    &mut ui, &mut renderer, &mut clipboard,
                    keys::Key::Character("c".into()), key::Code::KeyC,
                    keys::Modifiers::COMMAND, None,
                ).is_empty());
                assert_eq!(clipboard.0.as_deref(), Some("pha"), "{case}: actual selection");
            }
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            let mut messages = tap(
                &mut ui,
                &mut renderer,
                &mut clipboard,
                keys::Key::Named(key::Named::Enter),
                key::Code::Enter,
                keys::Modifiers::empty(),
                None,
            );
            assert!(matches!(messages.as_slice(), [Message::ChooseFolder]));
            let cache = ui.into_cache();
            let previous_generation = state.form_generation;
            // Never poll the native chooser future or deliver a selected folder.
            drop(update(&mut state, messages.remove(0)));
            let generation = state.form_generation;
            assert_ne!(generation, previous_generation);
            assert!(state.busy && state.creating);
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Choosing(generation))
            );
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let mut messages = Vec::new();
            let _ = ui.update(
                &[iced::Event::Window(iced::window::Event::Unfocused)],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard,
                &mut messages,
            );
            assert!(messages.is_empty());
            assert!(focused_ids(&mut ui, &renderer).is_empty());
            let cache = ui.into_cache();
            let stale = update(&mut state, Message::FolderChosen(previous_generation, None));
            assert_eq!(stale.units(), 0);
            drop(stale);
            assert!(state.busy);
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Choosing(generation))
            );

            let focus = update(&mut state, Message::FolderChosen(generation, None));
            assert!(state.creating && !state.busy && state.form_operation.is_none());
            assert_eq!(state.draft_name, "alpha omega");
            assert_eq!(state.draft_mode, original_mode);
            assert!(state.draft_path.is_none() && state.sets.is_empty());
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let _ = ui.update(
                &[iced::Event::Window(iced::window::Event::Focused)],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard,
                &mut messages,
            );
            assert!(messages.is_empty());
            // Only the cancellation reducer's operation may restore focus.
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            if selection_steps != 0 {
                // One public extension discriminates direction: reversed 5→2
                // becomes 5→3, while forward 2→5 becomes 2→6. No reselection.
                assert!(tap(
                    &mut ui, &mut renderer, &mut clipboard,
                    keys::Key::Named(key::Named::ArrowRight), key::Code::ArrowRight,
                    keys::Modifiers::SHIFT, None,
                ).is_empty());
            }
            let messages = tap(
                &mut ui,
                &mut renderer,
                &mut clipboard,
                keys::Key::Character("Z".into()),
                key::Code::KeyZ,
                keys::Modifiers::SHIFT,
                Some("Z"),
            );
            assert!(
                matches!(messages.as_slice(), [Message::DraftName(name)] if name == expected),
                "{case}: chooser Cancel must retain the caret/directed range; got {messages:?}, expected {expected:?}"
            );
            // Inspect the actual text edit only; no save or further action runs.
        }
    }

    #[test]
    fn chooser_cancel_reveals_selected_name_in_the_first_widget_action() {
        use iced::advanced::clipboard::{Clipboard, Kind};
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Outcome, Scrollable};
        use futures::FutureExt;
        use iced::keyboard::{self as keys, key};

        struct Probe {
            scroll_id: Id,
            scroll: Option<(Rectangle, Rectangle, Vector)>,
            name: Option<Rectangle>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self, id: Option<&Id>, bounds: Rectangle, content: Rectangle,
                offset: Vector, _: &mut dyn Scrollable,
            ) {
                if id == Some(&self.scroll_id) {
                    assert!(self.scroll.replace((bounds, content, offset)).is_none());
                }
            }
            fn focusable(
                &mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable,
            ) {
                if id == Some(&Id::new("sync-name")) {
                    assert!(self.name.replace(bounds).is_none());
                }
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer, state: &State) -> Probe {
            let mut probe = Probe {
                scroll_id: format!("sync-create-fields:{}", state.form_generation).into(),
                scroll: None,
                name: None,
            };
            ui.operate(renderer, &mut probe);
            assert!(probe.scroll.is_some() && probe.name.is_some());
            probe
        }
        fn fully_visible(probe: &Probe) -> bool {
            let (viewport, _, offset) = probe.scroll.unwrap();
            let name = probe.name.unwrap();
            let x = name.x - offset.x;
            let y = name.y - offset.y;
            name.width > 0.0 && name.height > 0.0 &&
                x >= viewport.x && x + name.width <= viewport.x + viewport.width &&
                y >= viewport.y && y + name.height <= viewport.y + viewport.height
        }

        #[derive(Default)]
        struct LocalClipboard(Option<String>);
        impl Clipboard for LocalClipboard {
            fn read(&self, kind: Kind) -> Option<String> {
                (kind == Kind::Standard).then(|| self.0.clone()).flatten()
            }
            fn write(&mut self, kind: Kind, contents: String) {
                assert_eq!(kind, Kind::Standard);
                self.0 = Some(contents);
            }
        }
        fn tap(
            ui: &mut TestUi<'_>,
            renderer: &mut iced::Renderer,
            clipboard: &mut LocalClipboard,
            key: keys::Key,
            code: key::Code,
            modifiers: keys::Modifiers,
            text: Option<&str>,
        ) -> Vec<Message> {
            let events = [
                iced::Event::Keyboard(keys::Event::ModifiersChanged(modifiers)),
                iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key.clone(),
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                    text: text.map(Into::into),
                    repeat: false,
                }),
                iced::Event::Keyboard(keys::Event::KeyReleased {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: key::Physical::Code(code),
                    location: keys::Location::Standard,
                    modifiers,
                }),
                iced::Event::Keyboard(keys::Event::ModifiersChanged(keys::Modifiers::empty())),
            ];
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &events,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                &mut messages,
            );
            assert_eq!(statuses[1], iced::event::Status::Captured);
            messages
        }

        let mut renderer = focus_test_renderer();
        let mut state = responsive_empty_state(Instant::now());
        state.width = 560.0;
        let size = Size::new(560.0, 480.0);
        let focus = update(&mut state, Message::Add);
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert!(state.sets.is_empty() && state.draft_path.is_none());
        let original_mode = state.draft_mode;
        // Static visible rows create natural overflow; no group action is sent.
        state.draft_available_groups = (0..8)
            .map(|n| admin_group(&format!("Additional group {n}"), "account-a"))
            .collect();
        let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
        apply_focus_task(&mut ui, &renderer, focus);
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let mut clipboard = LocalClipboard::default();
        // Seed through the actual editor, not a draft/cursor assignment.
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            &[iced::Event::InputMethod(
                iced::advanced::input_method::Event::Commit("alpha omega".into()),
            )],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert_eq!(statuses, [iced::event::Status::Captured]);
        assert!(
            matches!(messages.as_slice(), [Message::DraftName(name)] if name == "alpha omega")
        );
        let cache = ui.into_cache();
        let typed = update(&mut state, messages.remove(0));
        assert_eq!(typed.units(), 0);
        drop(typed);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        for (character, code) in [("a", key::Code::KeyA), ("c", key::Code::KeyC)] {
            assert!(tap(
                &mut ui,
                &mut renderer,
                &mut clipboard,
                keys::Key::Character(character.into()),
                code,
                keys::Modifiers::COMMAND,
                None,
            )
            .is_empty());
        }
        // Ctrl+C observes the actual Ctrl+A selection without changing it.
        assert_eq!(clipboard.0.as_deref(), Some("alpha omega"));
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let initial = inspect(&mut ui, &renderer, &state);
        let (viewport, content, offset) = initial.scroll.unwrap();
        assert!(fully_visible(&initial), "Name initially fits and is visible");
        assert!(content.height - viewport.height > offset.y + viewport.height,
            "fixture must naturally overflow by more than one page");
        let event = keyboard::tests::page_key(true, keys::Modifiers::empty());
        let mut page_messages = Vec::new();
        let (_, statuses) = ui.update(
            std::slice::from_ref(&event), mouse::Cursor::Unavailable,
            &mut renderer, &mut clipboard, &mut page_messages,
        );
        assert!(page_messages.is_empty(), "PageDown must not edit or activate");
        assert_eq!(statuses.len(), 1);
        let routed = key_event(event, statuses[0], iced::window::Id::unique());
        assert!(routed.as_ref().is_none_or(|message|
            matches!(message, Message::PageConfirmation(true))));
        let cache = ui.into_cache();
        let page = routed.map(|message| update(&mut state, message));
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        if let Some(page) = page {
            apply_focus_task(&mut ui, &renderer, page);
        }
        let clipped = inspect(&mut ui, &renderer, &state);
        let (viewport, _, offset) = clipped.scroll.unwrap();
        let name = clipped.name.unwrap();
        assert!(offset.y > initial.scroll.unwrap().2.y);
        assert!(name.y + name.height - offset.y <= viewport.y,
            "public PageDown must put the entire focused Name above the viewport");
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        clipboard.0 = None;
        assert!(tap(
            &mut ui, &mut renderer, &mut clipboard,
            keys::Key::Character("c".into()), key::Code::KeyC,
            keys::Modifiers::COMMAND, None,
        ).is_empty());
        assert_eq!(clipboard.0.as_deref(), Some("alpha omega"),
            "public paging must retain the actual selected range");

        let mut messages = tap(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            keys::Key::Named(key::Named::Enter),
            key::Code::Enter,
            keys::Modifiers::empty(),
            None,
        );
        assert!(matches!(messages.as_slice(), [Message::ChooseFolder]));
        let cache = ui.into_cache();
        let previous_generation = state.form_generation;
        // Never poll the native chooser future or deliver a selected folder.
        drop(update(&mut state, messages.remove(0)));
        let generation = state.form_generation;
        assert_ne!(generation, previous_generation);
        assert!(state.busy && state.creating);
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Choosing(generation))
        );
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[iced::Event::Window(iced::window::Event::Unfocused)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert!(messages.is_empty());
        assert!(focused_ids(&mut ui, &renderer).is_empty());
        let cache = ui.into_cache();
        let stale = update(&mut state, Message::FolderChosen(previous_generation, None));
        assert_eq!(stale.units(), 0);
        drop(stale);
        assert!(state.busy);
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Choosing(generation))
        );

        let focus = update(&mut state, Message::FolderChosen(generation, None));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert_eq!(state.draft_name, "alpha omega");
        assert_eq!(state.draft_mode, original_mode);
        assert!(state.draft_path.is_none() && state.sets.is_empty());
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        let _ = ui.update(
            &[iced::Event::Window(iced::window::Event::Focused)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert!(messages.is_empty());
        let before_action = inspect(&mut ui, &renderer, &state);
        assert!(!fully_visible(&before_action),
            "the rebuilt form must still require a reveal before its Cancel action");
        let declared_actions = focus.units();
        let mut stream = iced_runtime::task::into_stream(focus).expect("Cancel widget action");
        {
            let action = stream.next().now_or_never()
                .expect("Cancel must immediately produce its widget action")
                .expect("Cancel widget action must exist");
            let iced_runtime::Action::Widget(mut operation) = action else {
                panic!("Cancel must produce a widget action, not external work");
            };
            // Exactly one desktop action. Its Outcome::Chain passes are
            // synchronous; do not poll a second action before observing geometry.
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    Outcome::None | Outcome::Some(()) => break,
                }
            }
        }
        let revealed = inspect(&mut ui, &renderer, &state);
        assert!(fully_visible(&revealed),
            "Cancel's first widget action must reveal the entire selected Name; name={:?}, scroll={:?}",
            revealed.name, revealed.scroll);
        assert!(revealed.scroll.unwrap().2.y < before_action.scroll.unwrap().2.y,
            "the first widget action must actually reduce the clipped offset");
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
        let messages = tap(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            keys::Key::Character("Z".into()),
            key::Code::KeyZ,
            keys::Modifiers::SHIFT,
            Some("Z"),
        );
        assert!(
            matches!(messages.as_slice(), [Message::DraftName(name)] if name == "Z"),
            "Chooser Cancel must preserve the selected Name range for unassisted replacement; got {messages:?}"
        );
        assert_eq!(declared_actions, 1, "Cancel must have no delayed reveal action");
        assert!(stream.next().now_or_never()
            .expect("the sole completed widget action must exhaust the task").is_none(),
            "Cancel must not queue a later widget action");
        // No chooser/save future, paint, blink, timer or extra action was driven.
    }

    #[test]
    fn name_enter_follows_primary_folder_action_after_correction() {
        let mut renderer = focus_test_renderer();
        let mut state = editing_space(false);
        state.form_error = None;
        for retry in [false, true] {
            if retry {
                state.draft_path = Some(PathBuf::from("chosen-folder"));
                state.form_error = Some("Name is too long".into());
                drop(update(&mut state, Message::DraftName("Corrected".into())));
            }
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-name"));
            let messages = press_enter(&mut ui, &mut renderer);
            assert!(
                matches!(
                    (retry, messages.as_slice()),
                    (false, [Message::ChooseFolder]) | (true, [Message::RetrySave])
                ),
                "retry={retry}, messages={messages:?}"
            );
        }

        // Keep the corrected failed draft, then cancel a replacement choice.
        // Exercise the mounted controls at the native minimum size.
        state.width = 560.0;
        let size = Size::new(state.width, 480.0);
        let retained_path = state.draft_path.clone();
        let retained_mode = state.draft_mode;
        let retained_groups = state.draft_groups.clone();
        assert_eq!(retained_path, Some(PathBuf::from("chosen-folder")));
        assert_eq!(state.draft_name, "Corrected");
        assert_eq!(state.form_error.as_deref(), Some("Name is too long"));

        let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus("centeralsync-control-8:"),
        );
        assert_eq!(
            focused_ids(&mut ui, &renderer),
            [iced::advanced::widget::Id::new("centeralsync-control-8:")]
        );
        let mut messages = press_enter(&mut ui, &mut renderer);
        assert!(matches!(messages.as_slice(), [Message::ChooseFolder]));
        let cache = ui.into_cache();

        // Do not poll the native chooser future or start any save work.
        drop(update(&mut state, messages.remove(0)));
        let generation = state.form_generation;
        assert!(state.busy && state.creating);
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Choosing(generation))
        );
        assert!(state.form_error.is_none());
        let cache = TestUi::build(view(&state), size, cache, &mut renderer).into_cache();

        let focus = update(&mut state, Message::FolderChosen(generation, None));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert_eq!(state.draft_path, retained_path);
        assert_eq!(state.draft_name, "Corrected");
        assert_eq!(state.draft_mode, retained_mode);
        assert_eq!(state.draft_groups, retained_groups);
        assert!(state.form_error.is_none());
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        // Use only the cancellation reducer's returned focus operation.
        apply_focus_task(&mut ui, &renderer, focus);
        assert_eq!(
            focused_ids(&mut ui, &renderer),
            [iced::advanced::widget::Id::new("sync-name")]
        );
        let messages = press_enter(&mut ui, &mut renderer);
        assert!(
            matches!(messages.as_slice(), [Message::RetrySave]),
            "Canceling a replacement chooser must keep Name Enter on the retained folder's save action; got {messages:?}"
        );
        // Inspect the actual widget message only; never dispatch this save.
    }

    fn available_space(account: &str, id: &str) -> AvailableSet {
        AvailableSet {
            can_write: None,
            account_id: account.into(),
            id: id.into(),
            name: id.into(),
        }
    }

    fn admin_group(id: &str, account: &str) -> GroupRecord {
        GroupRecord {
            id: id.into(),
            name: id.into(),
            members: vec![centeral_sdk::protocol::GroupMember {
                public_key: account.into(),
                role: centeral_sdk::protocol::GroupRole::Admin,
            }],
            resources: vec![],
            created_at: 0,
        }
    }

    #[test]
    fn mounted_create_and_attach_keep_the_retry_editor_and_choose_button_distinct() {
        use iced::advanced::widget::{Id, operation::Scrollable};

        struct Parts {
            scroll_id: Id,
            scroll: Option<(Rectangle, Vector)>,
            texts: Vec<(String, Rectangle)>,
        }
        impl Operation for Parts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.texts.push((value.to_owned(), bounds));
            }
            fn scrollable(&mut self, id: Option<&Id>, bounds: Rectangle, _: Rectangle,
                          offset: Vector, _: &mut dyn Scrollable) {
                if id == Some(&self.scroll_id) {
                    assert!(self.scroll.replace((bounds, offset)).is_none());
                }
            }
        }
        impl Parts {
            fn one(&self, value: &str) -> Rectangle {
                let mut matching = self.texts.iter().filter(|(s, _)| s == value);
                let bounds = matching.next().expect(value).1;
                assert!(matching.next().is_none(), "{value} appears twice");
                assert!(bounds.width > 0.0 && bounds.height > 0.0);
                bounds
            }
        }
        fn parts(ui: &mut TestUi<'_>, renderer: &iced::Renderer, generation: u64) -> Parts {
            let mut p = Parts { scroll_id: format!("sync-create-fields:{generation}").into(),
                                scroll: None, texts: vec![] };
            ui.operate(renderer, &mut p);
            p
        }
        fn click(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer, bounds: Rectangle) -> Vec<Message> {
            let p = bounds.center();
            let mut out = vec![];
            let _ = ui.update(&[
                iced::Event::Mouse(mouse::Event::CursorMoved { position: p }),
                iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ], mouse::Cursor::Available(p), renderer, &mut iced::advanced::clipboard::Null, &mut out);
            out
        }

        let mut renderer = focus_test_renderer();
        for attach in [false, true] {
            let mut state = editing_space(attach);
            state.width = 560.0;
            state.form_generation = (1 << 32) + 7;
            // Reach retry through the real owner's failed configuration, without polling the work.
            drop(update(&mut state, Message::ChooseFolder));
            let first = state.form_generation;
            drop(update(&mut state, Message::FolderChosen(first, Some("selected-folder".into()))));
            let focus = update(&mut state, Message::Configured(first, Err("retry the selected folder".into())));
            let size = Size::new(state.width, 480.0);
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, focus);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            assert!(matches!(press_enter(&mut ui, &mut renderer).as_slice(), [Message::RetrySave]));
            let p = parts(&mut ui, &renderer, first);
            let (viewport, start) = p.scroll.unwrap();
            p.one(if attach { "Attach sync space" } else { "New sync space" });
            assert_eq!(p.texts.iter().any(|(s, _)| s == "Space ID: shared"), attach);
            p.one("Chosen folder: selected-folder");
            let choose = p.one("Choose folder…");
            let retry = p.one("Retry saving chosen folder");
            assert!(choose.y >= viewport.y + viewport.height && retry.y > choose.y);
            let cache = ui.into_cache();
            let page = update(&mut state, Message::PageConfirmation(true));
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, page);
            let paged = parts(&mut ui, &renderer, first);
            assert!(paged.scroll.unwrap().1.y > start.y);
            assert_eq!((paged.one("Choose folder…"), paged.one("Retry saving chosen folder")), (choose, retry));
            assert!(matches!(click(&mut ui, &mut renderer, retry).as_slice(), [Message::RetrySave]));
            let actions = click(&mut ui, &mut renderer, choose);
            assert!(matches!(actions.as_slice(), [Message::ChooseFolder]));
            let cache = ui.into_cache();
            for msg in actions { drop(update(&mut state, msg)); }
            let second = state.form_generation;
            assert_ne!(first, second);
            // Neither a previous owner's result nor a truncated current ticket owns this chooser.
            for stale in [first, u64::from(second as u32)] {
                drop(update(&mut state, Message::FolderChosen(stale, Some("foreign-path".into()))));
                assert_eq!(state.form_operation, Some(FormOperation::Choosing(second)));
                assert_eq!(state.draft_path.as_deref(), Some(std::path::Path::new("selected-folder")));
            }
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let busy = parts(&mut ui, &renderer, second);
            assert!(click(&mut ui, &mut renderer, busy.one("Choosing folder…")).is_empty());
            assert!(click(&mut ui, &mut renderer, busy.one("Retry saving chosen folder")).is_empty());
            let cache = ui.into_cache();
            let back = update(&mut state, Message::FolderChosen(second, None));
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, back);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-name")]);
            assert!(matches!(press_enter(&mut ui, &mut renderer).as_slice(), [Message::RetrySave]));
            assert_eq!(state.draft_name, "unsaved Ω");
            assert_eq!(state.pending_attach.is_some(), attach);
        }
    }

    #[test]
    fn new_space_group_choices_require_unique_admin_membership() {
        use centeral_sdk::protocol::GroupRole;
        use iced::advanced::widget::Id;

        #[derive(Default)]
        struct Guidance(Vec<Rectangle>);
        impl Operation for Guidance {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if value.contains("requires group admin access") {
                    self.0.push(bounds);
                }
            }
        }

        let mut renderer = focus_test_renderer();
        for width in [1180.0, 560.0] {
            for case in [
                "admin",
                "member",
                "missing",
                "other-account",
                "ambiguous",
                "no-account",
            ] {
                let mut state = editing_space(false);
                state.width = width;
                state.draft_groups.clear();
                state.form_error = None;
                let mut group = admin_group("choice", "ACCOUNT-A");
                match case {
                    "member" => group.members[0].role = GroupRole::Member,
                    "missing" => group.members.clear(),
                    "other-account" => group.members[0].public_key = "account-b".into(),
                    "ambiguous" => group.members.push(group.members[0].clone()),
                    "no-account" => state.draft_account_id = None,
                    "admin" => {}
                    _ => unreachable!(),
                }
                state.draft_available_groups = vec![group];
                let allowed = case == "admin";
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                let mut guidance = Guidance::default();
                ui.operate(&renderer, &mut guidance);
                assert_eq!(guidance.0.len(), usize::from(!allowed), "{case}");
                for bounds in guidance.0 {
                    assert!(bounds.width > 0.0 && bounds.height > 0.0);
                    assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= width);
                }
                apply_focus_task(&mut ui, &renderer, keyboard::focus("share-group:choice"));
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    if allowed {
                        vec![Id::new("share-group:choice")]
                    } else {
                        vec![]
                    },
                    "{case}: disabled choices must not own keyboard focus",
                );
                let messages = press_enter(&mut ui, &mut renderer);
                if allowed {
                    assert!(
                        matches!(messages.as_slice(), [Message::ToggleGroup(id, true)] if id == "choice")
                    );
                } else {
                    assert!(
                        messages.is_empty(),
                        "{case}: Enter cannot select a disabled choice"
                    );
                }
                let cache = ui.into_cache();
                for message in messages {
                    drop(update(&mut state, message));
                }
                assert_eq!(state.draft_groups.contains("choice"), allowed);
                drop(update(
                    &mut state,
                    Message::ToggleGroup("choice".into(), true),
                ));
                assert_eq!(
                    state.draft_groups.contains("choice"),
                    allowed,
                    "{case}: update rechecks selection"
                );
                drop(update(
                    &mut state,
                    Message::ToggleGroup("unknown".into(), true),
                ));
                assert!(!state.draft_groups.contains("unknown"));

                // A retained choice remains removable after its metadata changes.
                state.draft_groups.insert("choice".into());
                let mut ui = test_ui(&state, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, keyboard::focus("share-group:choice"));
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    [Id::new("share-group:choice")]
                );
                let messages = press_enter(&mut ui, &mut renderer);
                assert!(
                    matches!(messages.as_slice(), [Message::ToggleGroup(id, false)] if id == "choice")
                );
                drop(ui);
                for message in messages {
                    drop(update(&mut state, message));
                }
                assert!(state.draft_groups.is_empty());
            }
        }

        let mut state = editing_space(true);
        state.draft_groups.clear();
        let mut group = admin_group("existing-share", "account-a");
        group.members[0].role = GroupRole::Member;
        state.draft_available_groups = vec![group];
        let mut ui = test_ui(&state, Default::default(), &mut renderer);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus("share-group:existing-share"),
        );
        let messages = press_enter(&mut ui, &mut renderer);
        assert!(
            matches!(messages.as_slice(), [Message::ToggleGroup(id, true)] if id == "existing-share")
        );
        drop(ui);
        for message in messages {
            drop(update(&mut state, message));
        }
        assert!(state.draft_groups.contains("existing-share"));
    }

    #[test]
    fn new_space_group_revalidation_error_retains_editable_draft_and_chosen_path() {
        let mut state = editing_space(false);
        let before = state.sets.clone();
        let draft_name = state.draft_name.clone();
        let path = PathBuf::from("chosen-folder");
        drop(update(&mut state, Message::ChooseFolder));
        let generation = state.form_generation;
        drop(update(
            &mut state,
            Message::FolderChosen(generation, Some(path.clone())),
        ));
        let error = centeralsync_core::Error::Centeral(
            "Sharing a new sync space requires group admin access. Deselect unsupported groups, or cancel and refresh groups before trying again.".into(),
        ).to_string();
        drop(update(
            &mut state,
            Message::Configured(generation, Err(error)),
        ));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        assert_eq!(state.sets, before);
        assert_eq!(state.draft_name, draft_name);
        assert_eq!(state.draft_path, Some(path));
        assert!(state.draft_groups.contains("group"));
        assert!(
            state
                .form_error
                .as_ref()
                .unwrap()
                .contains("requires group admin access")
        );
        drop(update(
            &mut state,
            Message::ToggleGroup("group".into(), false),
        ));
        assert!(state.draft_groups.is_empty());
        drop(update(&mut state, Message::RetrySave));
        assert_eq!(
            state.form_operation,
            Some(FormOperation::Saving(state.form_generation))
        );
        assert!(state.draft_groups.is_empty());
        assert_eq!(state.draft_name, draft_name);
    }

    #[test]
    fn group_activation_after_tab_in_one_native_batch_targets_next_control() {
        use iced::advanced::widget::Id;
        use iced::keyboard::{self as keys, key};

        fn pressed(named: key::Named, code: key::Code, modifiers: keys::Modifiers) -> iced::Event {
            iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(named),
                modified_key: keys::Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: keys::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        }

        let mut renderer = focus_test_renderer();
        for scenario in [
            "space-alone",
            "serialized-tab-space",
            "batched-tab-space",
            "serialized-shift-tab-enter",
            "batched-shift-tab-enter",
        ] {
            let backwards = scenario.contains("shift-tab");
            let initial_group = if backwards {
                "batch-group-b"
            } else {
                "batch-group-a"
            };
            let expected_group = if scenario == "space-alone" || backwards {
                "batch-group-a"
            } else {
                "batch-group-b"
            };
            let mut state = editing_space(false);
            state.width = 1180.0;
            state.form_error = None;
            state.draft_groups.clear();
            state.draft_available_groups = ["batch-group-a", "batch-group-b"]
                .into_iter()
                .map(|id| admin_group(id, "account-a"))
                .collect();
            let original_draft = (
                state.form_generation,
                state.draft_account_id.clone(),
                state.draft_name.clone(),
                state.draft_path.clone(),
            );
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus(format!("share-group:{initial_group}")),
            );
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(format!("share-group:{initial_group}"))],
                "{scenario}: the actual starting group must own focus"
            );

            let tab = pressed(
                key::Named::Tab,
                key::Code::Tab,
                if backwards {
                    keys::Modifiers::SHIFT
                } else {
                    keys::Modifiers::empty()
                },
            );
            let activation = if backwards {
                pressed(
                    key::Named::Enter,
                    key::Code::Enter,
                    keys::Modifiers::empty(),
                )
            } else {
                pressed(
                    key::Named::Space,
                    key::Code::Space,
                    keys::Modifiers::empty(),
                )
            };
            let batches = match scenario {
                "space-alone" => vec![vec![activation]],
                "serialized-tab-space" | "serialized-shift-tab-enter" => {
                    vec![vec![tab], vec![activation]]
                }
                "batched-tab-space" | "batched-shift-tab-enter" => vec![vec![tab, activation]],
                _ => unreachable!(),
            };
            let mut cache = ui.into_cache();
            let mut activations = Vec::new();
            let window = iced::window::Id::unique();

            for (batch_index, events) in batches.iter().enumerate() {
                let mut ui = test_ui(&state, cache, &mut renderer);
                let focus_before = focused_ids(&mut ui, &renderer);
                let mut widget_messages = Vec::new();
                // The native shell delivers the whole slice before broadcasting
                // statuses. Do not run a focus task between these input events.
                let (_, statuses) = ui.update(
                    events,
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut widget_messages,
                );
                assert_eq!(statuses.len(), events.len());
                let focus_after_widgets = focused_ids(&mut ui, &renderer);
                let raw_messages = format!("{widget_messages:?}");
                let batch_activations: Vec<_> = widget_messages
                    .iter()
                    .filter_map(|message| match message {
                        Message::ToggleGroup(id, selected) => Some((id.clone(), *selected)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    batch_activations.len(),
                    widget_messages.len(),
                    "{scenario}: unexpected widget messages: {raw_messages}"
                );
                activations.extend(batch_activations.clone());

                // Subscriptions cannot produce their response before UI.update
                // returns. Process widget messages first, then those responses;
                // rebuild and execute their immediate widget operations last.
                let subscription_messages: Vec<_> = events
                    .iter()
                    .cloned()
                    .zip(statuses.iter().copied())
                    .filter_map(|(event, status)| key_event(event, status, window))
                    .collect();
                let raw_subscriptions = format!("{subscription_messages:?}");
                cache = ui.into_cache();
                for message in widget_messages {
                    assert_eq!(update(&mut state, message).units(), 0);
                }
                let mut focus_tasks = Vec::new();
                for message in subscription_messages {
                    assert!(
                        matches!(message, Message::MoveFocus(direction) if direction == backwards)
                    );
                    focus_tasks.push(update(&mut state, message));
                }
                let mut ui = test_ui(&state, cache, &mut renderer);
                for task in focus_tasks {
                    apply_focus_task(&mut ui, &renderer, task);
                }
                let focus_after_tasks = focused_ids(&mut ui, &renderer);
                eprintln!(
                    "KEYBOARD_BATCH scenario={scenario} batch={batch_index} events={events:?} \
                     statuses={statuses:?} widget_messages={raw_messages} \
                     subscription_messages={raw_subscriptions} focus_before={focus_before:?} \
                     focus_after_widgets={focus_after_widgets:?} \
                     focus_after_tasks={focus_after_tasks:?}"
                );
                let expected_focus = format!("share-group:{expected_group}");
                assert_eq!(
                    focus_after_tasks,
                    [Id::from(expected_focus)],
                    "{scenario}: serialized control establishes the actual next focus target"
                );
                cache = ui.into_cache();
            }

            assert_eq!(
                (
                    state.form_generation,
                    state.draft_account_id.clone(),
                    state.draft_name.clone(),
                    state.draft_path.clone(),
                ),
                original_draft,
                "{scenario}: keyboard selection must preserve the same unsaved draft"
            );
            assert!(!state.busy && state.form_operation.is_none());
            assert_eq!(
                activations,
                vec![(expected_group.to_string(), true)],
                "{scenario}: the activation key must select the group reached by the preceding Tab exactly once"
            );
            assert_eq!(
                state.draft_groups,
                BTreeSet::from([expected_group.to_string()]),
                "{scenario}: no other group may be selected"
            );
        }
    }

    #[test]
    fn selected_folder_path_reflows_and_remains_reachable() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;

        #[derive(Default)]
        struct Labels {
            pending: Option<Id>,
            ancestors: Vec<Id>,
            text: Vec<(String, Rectangle, Option<Id>)>,
            scrolls: Vec<(Option<Id>, Rectangle, Vector)>,
        }
        impl Operation for Labels {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let entering = self.pending.take();
                if let Some(id) = &entering {
                    self.ancestors.push(id.clone());
                }
                visit(self);
                if entering.is_some() {
                    self.ancestors.pop();
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.text
                    .push((value.into(), bounds, self.ancestors.last().cloned()));
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                viewport: Rectangle,
                _: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending = id.cloned();
                self.scrolls.push((id.cloned(), viewport, offset));
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Labels {
            let mut labels = Labels::default();
            ui.operate(renderer, &mut labels);
            labels
        }

        // A valid directory component can exceed a whole viewport without spaces.
        let path = format!("/home/user/Documents/{0}/{0}/files", "W".repeat(240));
        iced::advanced::graphics::text::font_system()
            .write()
            .unwrap()
            .load_font(std::borrow::Cow::Borrowed(include_bytes!(
                "../../centeral/assets/SpaceGrotesk.ttf"
            )));
        let mut renderer =
            futures::executor::block_on(<iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::with_name("Space Grotesk"),
                16.0.into(),
                Some("tiny-skia"),
            ))
            .unwrap();
        let line = iced::advanced::text::LineHeight::default()
            .to_absolute(12.0.into())
            .0;
        for width in [560.0, 1180.0] {
            let (mut state, startup) = boot();
            drop(startup);
            state.width = width;
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets[0].local_root = PathBuf::from(&path);
            drop(update(&mut state, Message::Loaded(Ok(loaded))));
            let set = selected_set(&state).unwrap().clone();
            let detail_id = Id::from(folder_detail_scroll_id(&set));
            let mut ui = TestUi::build(
                view(&state),
                Size::new(width, 480.0),
                Default::default(),
                &mut renderer,
            );
            let labels = inspect(&mut ui, &renderer);
            // The first full path is the header; the later copy labels Remove.
            let header = labels
                .text
                .iter()
                .find(|(value, _, scroll)| value == &path && scroll.as_ref() == Some(&detail_id))
                .unwrap()
                .1;
            let space_id = labels
                .text
                .iter()
                .find(|(value, _, scroll)| {
                    value == &format!("Space ID: {}", set.id) && scroll.as_ref() == Some(&detail_id)
                })
                .unwrap()
                .1;
            let (_, viewport, mut offset) = labels
                .scrolls
                .iter()
                .find(|(id, _, _)| id.as_ref() == Some(&detail_id))
                .cloned()
                .unwrap();
            assert!(
                header.height > 6.0 * line,
                "the complete path must reflow at width {width}: {header:?}"
            );
            assert!(
                header.x + header.width <= viewport.x + viewport.width - 10.0 + 0.5,
                "path must fit before the scrollbar"
            );
            assert!(
                space_id.y >= header.y + header.height,
                "the space ID must follow the complete path"
            );

            for _ in 0..32 {
                let hidden = header.y + header.height - offset.y - viewport.y - viewport.height;
                if hidden <= 0.5 {
                    break;
                }
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels {
                            x: 0.0,
                            y: -hidden.min(viewport.height / 2.0),
                        },
                    })],
                    mouse::Cursor::Available(viewport.center()),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(messages.is_empty());
                assert_eq!(statuses, [iced::event::Status::Captured]);
                let next = inspect(&mut ui, &renderer)
                    .scrolls
                    .into_iter()
                    .find(|(id, _, _)| id.as_ref() == Some(&detail_id))
                    .unwrap()
                    .2;
                assert!(
                    next.y > offset.y,
                    "ordinary wheel input must reveal the path"
                );
                offset = next;
            }
            let last_line_bottom = header.y + header.height - offset.y;
            if width == 560.0 {
                assert!(
                    offset.y > 0.0,
                    "the compact case must exercise wheel scrolling"
                );
            }
            assert!(last_line_bottom <= viewport.y + viewport.height + 0.5);
            assert!(last_line_bottom - line >= viewport.y - 0.5);
            let open = Id::from(open_folder_control_id(&set));
            apply_focus_task(&mut ui, &renderer, keyboard::focus(open.clone()));
            assert_eq!(focused_ids(&mut ui, &renderer), [open]);
            assert!(matches!(press_enter(&mut ui, &mut renderer).as_slice(),
                        [Message::OpenFolder(folder)] if folder == &set.local_root));
            // Inspect the intent only; never launch a file manager or run a sync.
        }
    }

    #[test]
    fn available_space_name_wraps_without_covering_attach() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Focusable;

        #[derive(Default)]
        struct Labels {
            text: Vec<(String, Rectangle)>,
            controls: Vec<(Id, Rectangle)>,
        }
        impl Operation for Labels {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.text.push((value.into(), bounds));
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push((id.clone(), bounds));
                }
            }
        }

        let name = "W".repeat(240);
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            let (mut state, startup) = boot();
            drop(startup);
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            let account = state.account_id.as_deref().unwrap();
            let mut available = available_space(account, "unattached-space");
            available.name = name.clone();
            let control = Id::from(format!(
                "centeralsync-control-3:{}:{}",
                available.account_id, available.id
            ));
            state.available = vec![available.clone()];
            let mut ui = TestUi::build(
                view(&state),
                Size::new(width, 480.0),
                Default::default(),
                &mut renderer,
            );
            let mut labels = Labels::default();
            ui.operate(&renderer, &mut labels);
            let bounds = |value: &str| {
                let found: Vec<_> = labels
                    .text
                    .iter()
                    .filter(|(text, _)| text == value)
                    .collect();
                assert_eq!(found.len(), 1, "one complete {value:?} label");
                found[0].1
            };
            let title = bounds(&name);
            let attach = bounds("Attach");
            assert!(
                title.height > 26.0,
                "unbroken names must wrap at width {width}: {title:?}"
            );
            assert!(
                title.x + title.width < attach.x,
                "name must leave Attach readable"
            );
            let row = labels.controls.iter().find(|(id, _)| id == &control).unwrap().1;
            assert!(
                attach.x + attach.width <= row.x + row.width,
                "Attach must fit inside its row"
            );
            let space_id = bounds(&format!("Space ID: {}", available.id));
            assert!(
                space_id.y >= title.y + title.height,
                "space ID must follow the full name"
            );
            apply_focus_task(&mut ui, &renderer, keyboard::focus(control.clone()));
            assert_eq!(focused_ids(&mut ui, &renderer), [control]);
            let messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(messages.as_slice(), [Message::Attach(row)]
                if row.id == available.id && row.account_id == available.account_id));
            // Observe activation only; do not start an attachment or folder picker.
        }
    }

    #[test]
    fn valid_set_name_keeps_sidebar_details_and_keyboard_actions_readable() {
        use iced::advanced::renderer::Headless;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};
        use std::io::Write as _;

        #[derive(Clone, Debug, PartialEq)]
        struct ScrollFrame {
            id: Option<Id>,
            viewport: Rectangle,
            content: Rectangle,
            offset: Vector,
        }
        #[derive(Default)]
        struct Probe {
            pending: Option<ScrollFrame>,
            ancestors: Vec<ScrollFrame>,
            texts: Vec<(String, Rectangle, ScrollFrame)>,
            controls: Vec<(Id, Rectangle, Option<ScrollFrame>)>,
            focused: Vec<Id>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let entering = self.pending.take();
                let entered = entering.is_some();
                if let Some(frame) = entering {
                    self.ancestors.push(frame);
                }
                visit(self);
                if entered {
                    self.ancestors.pop();
                }
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                viewport: Rectangle,
                content: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending = Some(ScrollFrame {
                    id: id.cloned(),
                    viewport,
                    content,
                    offset,
                });
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if let Some(frame) = self.ancestors.last() {
                    self.texts.push((value.into(), bounds, frame.clone()));
                }
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls
                        .push((id.clone(), bounds, self.ancestors.last().cloned()));
                    if state.is_focused() {
                        self.focused.push(id.clone());
                    }
                }
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Probe {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            probe
        }
        fn named(probe: &Probe, value: &str, scroll: &Id) -> (Rectangle, ScrollFrame) {
            let rows: Vec<_> = probe
                .texts
                .iter()
                .filter(|(text, _, frame)| text == value && frame.id.as_ref() == Some(scroll))
                .collect();
            assert_eq!(rows.len(), 1, "one complete {value:?} node in {scroll:?}");
            (rows[0].1, rows[0].2.clone())
        }
        fn visible(bounds: Rectangle, offset: Vector) -> Rectangle {
            Rectangle {
                x: bounds.x - offset.x,
                y: bounds.y - offset.y,
                ..bounds
            }
        }
        fn inside(inner: Rectangle, outer: Rectangle) -> bool {
            [inner.x, inner.y, inner.width, inner.height]
                .iter()
                .all(|v| v.is_finite())
                && inner.width > 0.0
                && inner.height > 0.0
                && inner.x >= outer.x - 0.5
                && inner.y >= outer.y - 0.5
                && inner.x + inner.width <= outer.x + outer.width + 0.5
                && inner.y + inner.height <= outer.y + outer.height + 0.5
        }
        fn last_line_ink(
            pixels: &[u8],
            size: Size,
            text: Rectangle,
            line: f32,
            right: f32,
            reference_x: f32,
            visible_bounds: (Rectangle, Rectangle),
        ) -> usize {
            let (viewport, surface) = visible_bounds;
            let band = Rectangle {
                x: text.x,
                y: text.y + text.height - line,
                width: (text.x + text.width).min(right) - text.x,
                height: line,
            };
            let reference = Rectangle {
                x: reference_x,
                width: 1.0,
                ..band
            };
            if !inside(band, viewport)
                || !inside(band, surface)
                || !inside(reference, viewport)
                || !inside(reference, surface)
                || reference_x + 1.0 >= band.x
                || !inside(band, Rectangle::with_size(size))
                || !inside(reference, Rectangle::with_size(size))
            {
                return 0;
            }
            let x0 = band.x.ceil() as usize;
            let x1 = (band.x + band.width).floor() as usize;
            let y0 = (band.y + 1.0).ceil() as usize;
            let y1 = (band.y + band.height - 1.0).floor() as usize;
            let reference_x = reference_x.floor() as usize;
            if x0 >= x1 || y0 >= y1 {
                return 0;
            }
            let mut ink = 0;
            for y in y0..y1 {
                let reference = (y * size.width as usize + reference_x) * 4;
                for x in x0..x1 {
                    let offset = (y * size.width as usize + x) * 4;
                    if (0..3).any(|c| pixels[offset + c].abs_diff(pixels[reference + c]) > 12) {
                        ink += 1;
                    }
                }
            }
            ink
        }
        fn capture(
            ui: &mut TestUi<'_>,
            renderer: &mut iced::Renderer,
            theme: &Theme,
            directory: Option<&std::path::Path>,
            stage: &str,
            size: Size,
        ) -> Vec<u8> {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "redraw must not start application work"
            );
            ui.draw(
                renderer,
                theme,
                &renderer::Style {
                    text_color: theme.palette().text,
                },
                mouse::Cursor::Unavailable,
            );
            let pixels = renderer.screenshot(
                Size::new(size.width as u32, size.height as u32),
                1.0,
                theme.palette().background,
            );
            assert_eq!(pixels.len(), size.width as usize * size.height as usize * 4);
            if let Some(directory) = directory {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(directory.join(format!(
                        "sync-valid-set-name-light-{stage}-{}x480-1x.rgba",
                        size.width as u32,
                    )))
                    .expect("capture path must be fresh and owned by this run")
                    .write_all(&pixels)
                    .expect("write actual offscreen RGBA pixels");
            }
            pixels
        }

        static FONT_LOADED: std::sync::Once = std::sync::Once::new();
        FONT_LOADED.call_once(|| {
            iced::advanced::graphics::text::font_system()
                .write()
                .expect("the production font database must be available")
                .load_font(std::borrow::Cow::Borrowed(include_bytes!(
                    "../../centeral/assets/SpaceGrotesk.ttf"
                )));
        });
        let mut renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
            iced::Font::with_name("Space Grotesk"),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("the existing CPU renderer supports this layout diagnostic");
        let captures = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR").map(PathBuf::from);
        if let Some(directory) = &captures {
            assert!(directory.is_dir(), "capture directory must be pre-created");
        }
        // attach_local accepts up to 240 trimmed UTF-8 bytes. Keep every other
        // field short: this is one ordinary local name, not a path/error matrix.
        let name = "W".repeat(240);
        assert_eq!(name.len(), 240);
        let mut failures = Vec::new();
        // The native minimum is 560x480; 1180 exercises the supported wide layout.
        // Light only: these are layout/action diagnostics, not appearance passes.
        for width in [560.0, 1180.0] {
            let size = Size::new(width, 480.0);
            let (mut state, initial_load) = boot();
            drop(initial_load);
            state.width = width;
            state.system_dark = false;
            state.accent = Theme::Light.palette().primary;
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets[0].name = name.clone();
            drop(update(&mut state, Message::Loaded(Ok(loaded))));
            let set = selected_set(&state).unwrap().clone();
            let before = (
                state.selected.clone(),
                state.account_id.clone(),
                state.sets.clone(),
                state.notice.clone(),
                state.busy,
                state.syncing,
            );
            let draft_before = (
                state.draft_name.clone(),
                state.draft_path.clone(),
                state.draft_groups.clone(),
                state.draft_account_id.clone(),
                state.form_generation,
            );
            assert!(!state.busy && !state.syncing && !state.creating);
            assert!(state.form_operation.is_none() && state.pending_attach.is_none());
            let sidebar_id = Id::new("sync-sidebar-scroll");
            let detail_id = Id::from(folder_detail_scroll_id(&set));
            let select_id = Id::from(format!("centeralsync-control-2:{}", set.id));
            let open_id = Id::from(open_folder_control_id(&set));
            let actual_theme = theme(&state);
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-refresh"));
            let initial = inspect(&mut ui, &renderer);
            let (sidebar_name, sidebar) = named(&initial, &name, &sidebar_id);
            let (heading, detail) = named(&initial, &name, &detail_id);
            let (arrow, arrow_scroll) = named(&initial, "↕", &sidebar_id);
            let selected = initial
                .controls
                .iter()
                .find(|row| row.0 == select_id)
                .unwrap();
            assert_eq!(selected.2.as_ref(), Some(&sidebar));
            assert_eq!(arrow_scroll, sidebar);
            let row = visible(selected.1, sidebar.offset);
            let label = visible(sidebar_name, sidebar.offset);
            let arrow = visible(arrow, sidebar.offset);
            let pixels = capture(
                &mut ui,
                &mut renderer,
                &actual_theme,
                captures.as_deref(),
                "initial",
                size,
            );
            eprintln!(
                "{width}: sidebar={label:?}, row={row:?}, arrow={arrow:?}, heading={heading:?}, detail={detail:?}"
            );
            // Check real ink in the 10px sibling gap against left padding on the
            // SAME scanline, beyond the focus border and before row content.
            let column_right = arrow.x - 10.0;
            if label.x < row.x || label.x + label.width > column_right + 0.5 {
                failures.push(format!(
                    "{width}: sidebar name extends into the status-arrow gap"
                ));
            }
            let x0 = (column_right + 1.0).ceil();
            let x1 = (arrow.x - 1.0).floor();
            let y0 = label
                .y
                .max(sidebar.viewport.y)
                .max(row.y + 9.0)
                .max(0.0)
                .ceil();
            let y1 = (label.y + label.height)
                .min(sidebar.viewport.y + sidebar.viewport.height)
                .min(row.y + row.height - 9.0)
                .min(size.height)
                .floor();
            let reference_x = (row.x + 5.0).ceil();
            let admitted = [x0, x1, y0, y1, reference_x].iter().all(|v| v.is_finite())
                && inside(arrow, row)
                && x0 < x1
                && y0 < y1
                && x0 >= row.x + 9.0
                && x1 <= row.x + row.width - 9.0
                && x0 >= sidebar.viewport.x
                && x1 <= sidebar.viewport.x + sidebar.viewport.width
                && x0 >= 0.0
                && x1 <= size.width
                && y0 >= 0.0
                && y1 <= size.height
                && reference_x > row.x + 4.0
                && reference_x + 1.0 < row.x + 9.0
                && reference_x >= sidebar.viewport.x
                && reference_x + 1.0 <= sidebar.viewport.x + sidebar.viewport.width
                && reference_x >= 0.0
                && reference_x + 1.0 <= size.width;
            if !admitted {
                failures.push(format!(
                    "{width}: sidebar paint probe is not admitted: {row:?}, {label:?}, {arrow:?}"
                ));
            } else {
                let pixel = |x: usize, y: usize| {
                    let offset = (y * size.width as usize + x) * 4;
                    &pixels[offset..offset + 4]
                };
                let mut outside_ink = 0;
                for y in y0 as usize..y1 as usize {
                    for x in x0 as usize..x1 as usize {
                        outside_ink += usize::from(pixel(x, y) != pixel(reference_x as usize, y));
                    }
                }
                eprintln!(
                    "{width}: sidebar_gap={x0}..{x1}, y={y0}..{y1}, reference_x={reference_x}, outside_ink={outside_ink}"
                );
                if outside_ink != 0 {
                    failures.push(format!(
                        "{width}: name paints {outside_ink} pixels into the status-arrow gap"
                    ));
                }
            }
            // Full text in the node plus clipping is insufficient: the valid
            // sidebar name must reflow and its final line must actually be readable.
            if sidebar_name.height < 28.0 {
                failures.push(format!("{width}: sidebar name is clipped to one line"));
            }
            let sidebar_last = Rectangle {
                y: sidebar_name.y + sidebar_name.height
                    - iced::advanced::text::LineHeight::default()
                        .to_absolute(14.0.into())
                        .0,
                height: iced::advanced::text::LineHeight::default()
                    .to_absolute(14.0.into())
                    .0,
                ..sidebar_name
            };
            assert!(sidebar.viewport.height > 0.0);
            let sidebar_budget =
                (sidebar.content.height / sidebar.viewport.height).ceil() as usize + 2;
            assert!(sidebar_budget <= 128);
            let mut current_sidebar = sidebar.clone();
            for _ in 0..sidebar_budget {
                if sidebar_last.y + sidebar_last.height - current_sidebar.offset.y
                    <= current_sidebar.viewport.y + current_sidebar.viewport.height
                {
                    break;
                }
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels {
                            x: 0.0,
                            y: -current_sidebar.viewport.height.round(),
                        },
                    })],
                    mouse::Cursor::Available(current_sidebar.viewport.center()),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(messages.is_empty(), "sidebar wheel must not activate a row");
                assert_eq!(statuses, [iced::event::Status::Captured]);
                let (same_name, next) = named(&inspect(&mut ui, &renderer), &name, &sidebar_id);
                assert_eq!(same_name, sidebar_name);
                assert_eq!(next.viewport, sidebar.viewport);
                assert!(
                    next.offset.y > current_sidebar.offset.y,
                    "sidebar wheel must make progress"
                );
                current_sidebar = next;
            }
            if sidebar_last.y - current_sidebar.offset.y < current_sidebar.viewport.y {
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels {
                            x: 0.0,
                            y: sidebar_last.height,
                        },
                    })],
                    mouse::Cursor::Available(current_sidebar.viewport.center()),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(messages.is_empty());
                assert_eq!(statuses, [iced::event::Status::Captured]);
                current_sidebar = named(&inspect(&mut ui, &renderer), &name, &sidebar_id).1;
            }
            let sidebar_pixels = capture(
                &mut ui,
                &mut renderer,
                &actual_theme,
                captures.as_deref(),
                "sidebar-last-line",
                size,
            );
            assert_eq!(current_sidebar.offset.x, sidebar.offset.x);
            let current_row = visible(selected.1, current_sidebar.offset);
            let inner_row = Rectangle {
                x: current_row.x + 4.0,
                y: current_row.y + 9.0,
                width: current_row.width - 8.0,
                height: current_row.height - 18.0,
            };
            let current_label = visible(sidebar_name, current_sidebar.offset);
            let reference_x = (current_row.x + 5.0).ceil();
            let sidebar_ink = last_line_ink(
                &sidebar_pixels,
                size,
                current_label,
                sidebar_last.height,
                arrow.x - 10.0,
                reference_x,
                (current_sidebar.viewport, inner_row),
            );
            if !inside(
                visible(sidebar_last, current_sidebar.offset),
                current_sidebar.viewport,
            ) || sidebar_ink <= 4
            {
                failures.push(format!("{width}: complete sidebar final line must be reachable and paint; ink={sidebar_ink}"));
            }
            assert_eq!(
                named(&inspect(&mut ui, &renderer), &name, &detail_id).1,
                detail
            );
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-refresh")]);

            // 240 W glyphs at 28px cannot fit one line in either real viewport.
            // The complete node must reflow before the actual 10px opaque rail.
            if heading.height < 56.0
                || heading.x < detail.viewport.x
                || heading.x + heading.width
                    > detail.viewport.x + detail.viewport.width - 10.0 + 0.5
            {
                failures.push(format!(
                    "{width}: full detail name does not reflow before its rail: {heading:?}"
                ));
            }
            assert!(detail.viewport.height > 0.0);
            let last_line = Rectangle {
                y: heading.y + heading.height
                    - iced::advanced::text::LineHeight::default()
                        .to_absolute(28.0.into())
                        .0,
                height: iced::advanced::text::LineHeight::default()
                    .to_absolute(28.0.into())
                    .0,
                ..heading
            };
            let page_budget = (detail.content.height / detail.viewport.height).ceil() as usize + 2;
            assert!(page_budget <= 128);
            let mut current = detail.clone();
            for _ in 0..page_budget {
                if last_line.y + last_line.height - current.offset.y
                    <= current.viewport.y + current.viewport.height
                {
                    break;
                }
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::scroll_page(detail_id.clone(), true),
                );
                let (same_heading, next) = named(&inspect(&mut ui, &renderer), &name, &detail_id);
                assert_eq!(same_heading, heading);
                assert_eq!(next.viewport, detail.viewport);
                assert!(
                    next.offset.y > current.offset.y,
                    "bounded paging must make progress"
                );
                current = next;
            }
            if last_line.y - current.offset.y < current.viewport.y {
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels {
                            x: 0.0,
                            y: last_line.height,
                        },
                    })],
                    mouse::Cursor::Available(current.viewport.center()),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(messages.is_empty());
                assert_eq!(statuses, [iced::event::Status::Captured]);
                current = named(&inspect(&mut ui, &renderer), &name, &detail_id).1;
            }
            let detail_pixels = capture(
                &mut ui,
                &mut renderer,
                &actual_theme,
                captures.as_deref(),
                "last-line",
                size,
            );
            let current_heading = visible(heading, current.offset);
            let detail_ink = last_line_ink(
                &detail_pixels,
                size,
                current_heading,
                last_line.height,
                current.viewport.x + current.viewport.width - 10.0,
                (current_heading.x - 3.0).floor(),
                (current.viewport, current.viewport),
            );
            if !inside(visible(last_line, current.offset), current.viewport) || detail_ink <= 4 {
                failures.push(format!("{width}: complete detail final line must be reachable and paint; ink={detail_ink}"));
            }
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-refresh")]);

            // The production Tab widget operation must still reach selection and Open folder.
            // Inspect their Enter intents; never dispatch them or call a backend.
            for target in [&select_id, &open_id] {
                let budget = inspect(&mut ui, &renderer).controls.len() + 1;
                for _ in 0..budget {
                    if inspect(&mut ui, &renderer).focused == [target.clone()] {
                        break;
                    }
                    apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                }
                assert_eq!(
                    focused_ids(&mut ui, &renderer).as_slice(),
                    std::slice::from_ref(target),
                );
                let messages = press_enter(&mut ui, &mut renderer);
                if target == &select_id {
                    assert!(matches!(messages.as_slice(), [Message::Select(id)] if id == &set.id));
                } else {
                    assert!(
                        matches!(messages.as_slice(), [Message::OpenFolder(path)] if path == &set.local_root)
                    );
                    let observed = inspect(&mut ui, &renderer);
                    let open = observed
                        .controls
                        .iter()
                        .find(|row| row.0 == open_id)
                        .unwrap();
                    let frame = open.2.as_ref().unwrap();
                    if !inside(visible(open.1, frame.offset), frame.viewport) {
                        failures.push(format!("{width}: Tab does not reveal Open folder"));
                    }
                }
            }
            capture(
                &mut ui,
                &mut renderer,
                &actual_theme,
                captures.as_deref(),
                "open-focus",
                size,
            );
            drop(ui);
            assert_eq!(
                (
                    state.selected.clone(),
                    state.account_id.clone(),
                    state.sets.clone(),
                    state.notice.clone(),
                    state.busy,
                    state.syncing
                ),
                before
            );
            assert_eq!(
                (
                    state.draft_name.clone(),
                    state.draft_path.clone(),
                    state.draft_groups.clone(),
                    state.draft_account_id.clone(),
                    state.form_generation
                ),
                draft_before
            );
            assert!(
                !state.creating && state.form_operation.is_none() && state.pending_attach.is_none()
            );
            assert!(state.groups.is_empty() && state.available.is_empty());
        }
        assert!(
            failures.is_empty(),
            "valid local 240-byte name layout failures: {failures:?}"
        );
    }

    #[test]
    fn page_keys_scroll_the_focused_sidebar() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;
        use iced::keyboard::Modifiers;

        struct PaneOffsets<'a> {
            detail_id: &'a Id,
            sidebar: Option<(f32, bool)>,
            detail: Option<f32>,
        }

        impl Operation for PaneOffsets<'_> {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&Id::new("sync-sidebar-scroll")) {
                    self.sidebar = Some((translation.y, content.height > bounds.height));
                } else if id == Some(self.detail_id) {
                    assert!(content.height > bounds.height);
                    self.detail = Some(translation.y);
                }
            }
        }

        let (mut state, startup) = boot();
        drop(startup);
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets[0].name = "W".repeat(240);
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        state.notice = Some("A long folder diagnostic.\n".repeat(40));
        let folder = selected_set(&state).expect("loaded folder");
        let row_id = Id::from(format!("centeralsync-control-2:{}", folder.id));
        let detail_id = Id::from(folder_detail_scroll_id(folder));
        let selection = state.selected.clone();
        let size = Size::new(560.0, 480.0);
        let mut renderer = focus_test_renderer();
        let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
        apply_focus_task(&mut ui, &renderer, keyboard::focus(row_id.clone()));

        let offsets = |ui: &mut TestUi<'_>, renderer: &iced::Renderer| {
            let mut probe = PaneOffsets {
                detail_id: &detail_id,
                sidebar: None,
                detail: None,
            };
            ui.operate(renderer, &mut probe);
            let (sidebar, sidebar_overflows) = probe.sidebar.unwrap();
            (sidebar, probe.detail.unwrap(), sidebar_overflows)
        };
        let page_messages = |ui: &mut TestUi<'_>, renderer: &mut iced::Renderer, down, modifiers| {
            let event = keyboard::tests::page_key(down, modifiers);
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&event),
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages.extend(key_event(event, statuses[0], iced::window::Id::unique()));
            messages
        };
        for down in [true, false] {
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                std::slice::from_ref(&row_id)
            );
            let (sidebar_before, detail_before, sidebar_overflows) = offsets(&mut ui, &renderer);
            assert!(sidebar_overflows);
            let mut messages = page_messages(&mut ui, &mut renderer, down, Modifiers::empty());
            assert_eq!(messages.len(), 1, "one page key must route to one pane");

            let cache = ui.into_cache();
            let task = update(&mut state, messages.remove(0));
            assert_eq!(state.selected, selection);
            ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            let (sidebar_after, detail_after, _) = offsets(&mut ui, &renderer);
            assert!(
                if down {
                    sidebar_after > sidebar_before
                } else {
                    sidebar_after < sidebar_before
                },
                "Page key must move the focused sidebar: down={down}, before={sidebar_before}, after={sidebar_after}"
            );
            assert_eq!(detail_after, detail_before);
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                std::slice::from_ref(&row_id)
            );
        }

        let before = offsets(&mut ui, &renderer);
        assert!(page_messages(&mut ui, &mut renderer, true, Modifiers::SHIFT).is_empty());
        assert_eq!(offsets(&mut ui, &renderer), before);
        assert_eq!(
            focused_ids(&mut ui, &renderer),
            std::slice::from_ref(&row_id)
        );

        for (size, focus, expect_sidebar_overflow) in [
            (size, Id::new("sync-refresh"), true),
            (Size::new(1180.0, 720.0), row_id, false),
        ] {
            ui = ui.relayout(size, &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(focus.clone()));
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                std::slice::from_ref(&focus)
            );
            let (sidebar_before, detail_before, sidebar_overflows) = offsets(&mut ui, &renderer);
            assert_eq!(sidebar_overflows, expect_sidebar_overflow);
            let messages = page_messages(&mut ui, &mut renderer, true, Modifiers::empty());
            assert!(matches!(messages.as_slice(), [Message::PageConfirmation(true)]));
            let cache = ui.into_cache();
            let task = update(&mut state, messages.into_iter().next().unwrap());
            assert_eq!(state.selected, selection);
            ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            let (sidebar_after, detail_after, _) = offsets(&mut ui, &renderer);
            assert_eq!(sidebar_after, sidebar_before);
            assert!(detail_after > detail_before);
            assert_eq!(focused_ids(&mut ui, &renderer), [focus]);
        }
    }

    #[test]
    fn selected_folder_page_keys_reach_long_diagnostics_without_changing_focus_or_target() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};
        #[derive(Default)]
        struct Probe {
            scrolls: Vec<(Option<Id>, Rectangle, Rectangle, Vector)>,
            controls: Vec<(Option<Id>, Rectangle)>,
            focused: Vec<Id>,
            guidance: Option<Rectangle>,
            diagnostic: Option<Rectangle>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.scrolls
                    .push((id.cloned(), bounds, content, translation));
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                if text.starts_with("Downloads are verified before replacing your files.") {
                    assert!(self.guidance.replace(bounds).is_none());
                } else if text.starts_with("Could not synchronize these files:\n") {
                    assert!(self.diagnostic.replace(bounds).is_none());
                }
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                self.controls.push((id.cloned(), bounds));
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.focused.push(id.clone());
                }
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Probe {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            probe
        }
        fn target(probe: &Probe, id: &Id) -> (Rectangle, Rectangle, Vector) {
            let row = probe
                .scrolls
                .iter()
                .find(|row| row.0.as_ref() == Some(id))
                .unwrap();
            (row.1, row.2, row.3)
        }
        fn page(down: bool) -> Message {
            key_event(
                keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            )
            .unwrap()
        }
        let mut renderer = focus_test_renderer();
        for width in [520.0, 560.0, 1180.0] {
            let (mut state, _) = boot();
            state.width = width;
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            state.notice = Some(format!(
                "Could not synchronize these files:\n{}",
                "A long nested folder could not be read; retry after restoring access.\n"
                    .repeat(64)
            ));
            let set = selected_set(&state).unwrap().clone();
            let id = Id::from(folder_detail_scroll_id(&set));
            let before = (
                state.selected.clone(),
                state.account_id.clone(),
                state.sets.clone(),
                state.notice.clone(),
                state.busy,
                state.syncing,
            );
            let down = update(&mut state, page(true));
            let up = update(&mut state, page(false));
            let stale = update(&mut state, page(true));
            let size = Size::new(width, 480.0);
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-refresh"));
            let initial = inspect(&mut ui, &renderer);
            let (viewport, content, translation) = target(&initial, &id);
            assert!(
                viewport.height > 0.0 && viewport.y >= 0.0 && viewport.y + viewport.height <= 480.5
            );
            assert!(content.height > viewport.height);
            let guidance = initial
                .guidance
                .expect("the selected folder guidance is laid out");
            // Iced's default opaque vertical rail occupies the last 10 logical pixels.
            // Its full width must be reserved before wrapping the paragraph, including
            // at the native 520-pixel minimum where the rail previously covered a glyph.
            let rail_start = viewport.x + viewport.width - 10.0;
            assert!(
                guidance.x >= viewport.x && guidance.x + guidance.width <= rail_start + 0.5,
                "guidance must wrap before the opaque scrollbar: guidance={guidance:?}, viewport={viewport:?}"
            );
            assert_eq!(translation.y, 0.0);
            let sync_id = Id::from(format!(
                "centeralsync-control-4:{}:{:?}",
                set.id, set.account_id
            ));
            let open_id = Id::from(open_folder_control_id(&set));
            let sync = initial
                .controls
                .iter()
                .find(|row| row.0.as_ref() == Some(&sync_id))
                .unwrap()
                .1;
            let open = initial
                .controls
                .iter()
                .find(|row| row.0.as_ref() == Some(&open_id))
                .unwrap()
                .1;
            let diagnostic = initial
                .diagnostic
                .expect("the selected folder's error text");
            assert!(sync.y + sync.height <= diagnostic.y);
            assert!(diagnostic.y + diagnostic.height <= open.y);
            assert!(diagnostic.height > 2.0 * viewport.height);
            assert!(
                initial
                    .controls
                    .iter()
                    .all(|(_, bounds)| !bounds.intersects(&diagnostic)),
                "the diagnostic paragraph itself has no focus stop"
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[keyboard::tests::page_key(
                    true,
                    iced::keyboard::Modifiers::empty(),
                )],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "paging must not activate Refresh or Sync"
            );
            apply_focus_task(&mut ui, &renderer, down);
            let moved = inspect(&mut ui, &renderer);
            assert_eq!(target(&moved, &id).2.y, viewport.height.round());
            assert_eq!(moved.focused, [Id::new("sync-refresh")]);
            let steps = ((content.height - viewport.height) / viewport.height).ceil() as usize + 1;
            assert!(steps <= 128);
            let mut reached_diagnostic = false;
            for _ in 0..steps {
                let page = inspect(&mut ui, &renderer);
                let top = viewport.y + target(&page, &id).2.y;
                reached_diagnostic |= top >= diagnostic.y
                    && top + viewport.height <= diagnostic.y + diagnostic.height;
                assert_eq!(page.focused, [Id::new("sync-refresh")]);
                apply_focus_task(&mut ui, &renderer, keyboard::scroll_page(id.clone(), true));
            }
            assert!(
                reached_diagnostic,
                "paging must reveal a full page of error text"
            );
            let bottom = target(&inspect(&mut ui, &renderer), &id);
            assert_eq!(bottom.2.y, (bottom.1.height - bottom.0.height).round());
            apply_focus_task(&mut ui, &renderer, up);
            assert!(target(&inspect(&mut ui, &renderer), &id).2.y < bottom.2.y);
            for _ in 0..steps {
                apply_focus_task(&mut ui, &renderer, keyboard::scroll_page(id.clone(), false));
            }
            assert_eq!(target(&inspect(&mut ui, &renderer), &id).2.y, 0.0);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new("sync-refresh")]);
            let cache = ui.into_cache();
            assert_eq!(
                (
                    state.selected.clone(),
                    state.account_id.clone(),
                    state.sets.clone(),
                    state.notice.clone(),
                    state.busy,
                    state.syncing
                ),
                before
            );
            // An operation emitted for the old folder cannot scroll a replacement identity.
            state.sets[0].local_root = PathBuf::from("replacement-folder");
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let before = inspect(&mut ui, &renderer);
            assert!(before.scrolls.iter().all(|row| row.0.as_ref() != Some(&id)));
            apply_focus_task(&mut ui, &renderer, stale);
            let after = inspect(&mut ui, &renderer);
            assert_eq!(after.scrolls, before.scrolls);
            assert_eq!(after.focused, before.focused);
            drop(ui);
            let mut other = set.clone();
            other.account_id = Some("other-account".into());
            assert_ne!(
                folder_detail_scroll_id(&set),
                folder_detail_scroll_id(&other)
            );
            other = set.clone();
            other.id = "other-space".into();
            assert_ne!(
                folder_detail_scroll_id(&set),
                folder_detail_scroll_id(&other)
            );
            state.selected = None;
            assert_eq!(update(&mut state, page(true)).units(), 1);
            state.selected = Some("missing-space".into());
            assert_eq!(update(&mut state, page(false)).units(), 1);
        }
    }

    #[test]
    fn confirmation_page_keys_scroll_text_without_changing_focus_or_ownership() {
        for modifiers in [
            iced::keyboard::Modifiers::SHIFT,
            iced::keyboard::Modifiers::CTRL,
            iced::keyboard::Modifiers::ALT,
            iced::keyboard::Modifiers::LOGO,
        ] {
            assert!(
                key_event(
                    keyboard::tests::page_key(true, modifiers),
                    iced::event::Status::Ignored,
                    iced::window::Id::unique(),
                )
                .is_none()
            );
        }
        assert!(
            key_event(
                keyboard::tests::page_key(false, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Captured,
                iced::window::Id::unique(),
            )
            .is_none()
        );
        fn page(down: bool) -> Message {
            key_event(
                keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            )
            .expect("unmodified ignored page key")
        }

        fn fixture(prefix: &str) -> State {
            let (mut state, _) = boot();
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets[0].account_id = None;
            loaded.sets[0].local_root = PathBuf::from(format!(
                "/public/{prefix}/{}",
                "long-folder-component/".repeat(128),
            ));
            let review = AccountConfirmation {
                set: loaded.sets[0].clone(),
                account_id: "account-a".into(),
            };
            let _ = update(&mut state, Message::Loaded(Ok(loaded)));
            let _ = update(&mut state, Message::Resized(560.0));
            let _ = update(&mut state, Message::ReviewAccount(review));
            state.draft_name = "retained sync draft".into();
            state
        }
        let mut state = fixture("original");
        let replacement = fixture("replacement");
        let target = state.account_review.clone();
        let down = update(&mut state, page(true));
        let up = update(&mut state, page(false));
        keyboard::tests::probe_confirmation_pages(
            [view(&state), view(&replacement)],
            None,
            down,
            up,
            "sync-account-details",
            "sync-account-cancel",
            iced::Size::new(560.0, 480.0),
        );
        assert_eq!(state.account_review, target);
        assert!(state.confirming_account.is_none() && state.form_operation.is_none());
        assert!(!state.busy);
        assert_eq!(state.draft_name, "retained sync draft");
        let _ = update(&mut state, Message::CancelAdd);
        assert!(state.account_review.is_none());
        assert!(selected_set(&state).is_some());
        assert_eq!(update(&mut state, page(true)).units(), 1);
        state.creating = true;
        assert_eq!(update(&mut state, page(false)).units(), 1);
        assert_eq!(state.draft_name, "retained sync draft");
    }

    #[test]
    fn create_retry_page_keys_reach_feedback_without_changing_draft_or_focus() {
        fn page(down: bool) -> Message {
            key_event(
                keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            )
            .expect("unmodified ignored page key")
        }

        fn failed_form(attaching: bool, repetitions: usize) -> State {
            let mut state = editing_space(attaching);
            state.width = 560.0;
            state.draft_available_groups = vec![GroupRecord {
                id: "group".into(),
                name: "Retained group".into(),
                members: vec![],
                resources: vec![],
                created_at: 0,
            }];
            let prior = state.form_generation;
            drop(update(&mut state, Message::ChooseFolder));
            let generation = state.form_generation;
            assert_eq!(generation, prior.wrapping_add(1));
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Choosing(generation))
            );
            drop(update(
                &mut state,
                Message::FolderChosen(
                    generation,
                    Some(PathBuf::from(format!(
                        "/public/{}",
                        "chosen-folder-component/".repeat(24)
                    ))),
                ),
            ));
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            drop(update(
                &mut state,
                Message::Configured(
                    generation,
                    Err(format!(
                        "Cannot save folder: {}",
                        "unbroken-failure-token".repeat(repetitions)
                    )),
                ),
            ));
            assert!(state.creating && !state.busy && state.form_operation.is_none());
            assert!(
                state
                    .form_error
                    .as_ref()
                    .unwrap()
                    .contains("Cannot save folder")
            );
            assert_eq!(state.form_generation, generation);
            state
        }

        // The attach fixture already opened and canceled one picker before the failed save.
        for (attaching, fields_id) in [
            (false, "sync-create-fields:2"),
            (true, "sync-create-fields:3"),
        ] {
            let mut state = failed_form(attaching, 96);
            let replacement = failed_form(attaching, 112);
            let mut reopened = failed_form(attaching, 96);
            drop(update(&mut reopened, Message::CancelAdd));
            drop(update(&mut reopened, Message::Add));
            assert!(reopened.creating);
            assert_ne!(reopened.form_generation, state.form_generation);
            let before = (
                (state.selected.clone(), state.draft_name.clone()),
                (state.account_id.clone(), state.draft_account_id.clone()),
                state.draft_groups.clone(),
                state.draft_path.clone(),
                state
                    .pending_attach
                    .as_ref()
                    .map(|row| (row.account_id.clone(), row.id.clone(), row.name.clone())),
                state.form_generation,
                state.form_operation,
                state.confirming_account,
                state.account_review.clone(),
                (state.busy, state.syncing),
                state.form_error.clone(),
                state.notice.clone(),
            );
            let down = update(&mut state, page(true));
            let up = update(&mut state, page(false));
            keyboard::tests::probe_confirmation_pages(
                [view(&state), view(&replacement)],
                Some(view(&reopened)),
                down,
                up,
                fields_id,
                "centeralsync-control-7:",
                Size::new(560.0, 480.0),
            );
            assert_eq!(
                (
                    (state.selected.clone(), state.draft_name.clone()),
                    (state.account_id.clone(), state.draft_account_id.clone()),
                    state.draft_groups.clone(),
                    state.draft_path.clone(),
                    state
                        .pending_attach
                        .as_ref()
                        .map(|row| { (row.account_id.clone(), row.id.clone(), row.name.clone()) }),
                    state.form_generation,
                    state.form_operation,
                    state.confirming_account,
                    state.account_review.clone(),
                    (state.busy, state.syncing),
                    state.form_error.clone(),
                    state.notice.clone(),
                ),
                before
            );

            // Paging remains UI-only while a retry owns the captured folder.
            drop(update(&mut state, Message::RetrySave));
            let generation = state.form_generation;
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            assert_eq!(update(&mut state, page(true)).units(), 1);
            assert_eq!(update(&mut state, Message::CancelAdd).units(), 0);
            assert!(state.busy && state.creating);
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            drop(update(
                &mut state,
                Message::Configured(generation, Err("retry still failed".into())),
            ));
            drop(update(&mut state, Message::CancelAdd));
            assert!(!state.creating);
            assert_eq!(update(&mut state, page(false)).units(), 1);
        }
    }

    #[test]
    fn create_form_page_events_and_thumb_drag_reach_identity_without_activation() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;

        struct Probe {
            id: Id,
            identity: String,
            scroll: Option<(Rectangle, Rectangle, Vector)>,
            identity_bounds: Option<Rectangle>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&self.id) {
                    assert!(self.scroll.replace((bounds, content, offset)).is_none());
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if value == self.identity {
                    assert!(self.identity_bounds.replace(bounds).is_none());
                }
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer, state: &State) -> Probe {
            let mut probe = Probe {
                id: Id::from(format!("sync-create-fields:{}", state.form_generation)),
                identity: draft_identity(state),
                scroll: None,
                identity_bounds: None,
            };
            ui.operate(renderer, &mut probe);
            assert!(probe.scroll.is_some() && probe.identity_bounds.is_some());
            probe
        }

        let size = Size::new(520.0, 480.0);
        let mut renderer = focus_test_renderer();
        let mut failures = Vec::new();
        for input in ["share-group:group", "sync-name", "thumb-drag"] {
            let mut state = editing_space(false);
            state.width = size.width;
            state.form_error = None;
            state.notice = None;
            let mut member = admin_group("member", "account-a");
            member.members[0].role = centeral_sdk::protocol::GroupRole::Member;
            state.draft_available_groups = vec![member, admin_group("group", "account-a")];
            state
                .draft_available_groups
                .extend((0..6).map(|n| admin_group(&format!("Additional group {n}"), "account-a")));
            assert!(state.draft_groups.contains("group"));
            let before = (
                state.draft_name.clone(),
                state.draft_groups.clone(),
                state.draft_path.clone(),
                state.draft_account_id.clone(),
                state.form_generation,
                state.sets.clone(),
            );
            let focused = if input == "thumb-drag" {
                "share-group:group"
            } else {
                input
            };
            let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(focused));
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::new(focused)]);
            let initial = inspect(&mut ui, &renderer, &state);
            let (viewport, content, offset) = initial.scroll.unwrap();
            let maximum = (content.height - viewport.height).round();
            eprintln!(
                "FORM_INPUT_INITIAL input={input} viewport={viewport:?} content={content:?} offset={offset:?} identity={:?}",
                initial.identity_bounds
            );
            assert!(viewport.height > 0.0 && maximum > offset.y + viewport.height);
            assert!(initial.identity_bounds.unwrap().y - offset.y >= viewport.y + viewport.height);

            if input == "thumb-drag" {
                // Stock Iced 0.14 vertical scrollbars are 10 logical pixels wide;
                // their thumb uses the actual viewport/content ratio and offset.
                let ratio = viewport.height / content.height;
                let thumb_height = (viewport.height * ratio).max(2.0);
                let start = iced::Point::new(
                    viewport.x + viewport.width - 5.0,
                    viewport.y + offset.y * ratio + thumb_height / 2.0,
                );
                let end =
                    iced::Point::new(start.x, viewport.y + viewport.height - thumb_height / 2.0);
                for (phase, position, event) in [
                    (
                        "move-to-thumb",
                        start,
                        mouse::Event::CursorMoved { position: start },
                    ),
                    (
                        "press",
                        start,
                        mouse::Event::ButtonPressed(mouse::Button::Left),
                    ),
                    (
                        "held-move",
                        end,
                        mouse::Event::CursorMoved { position: end },
                    ),
                    (
                        "release",
                        end,
                        mouse::Event::ButtonReleased(mouse::Button::Left),
                    ),
                    (
                        "unpressed-move",
                        start,
                        mouse::Event::CursorMoved { position: start },
                    ),
                ] {
                    let mut messages = Vec::new();
                    let (_, statuses) = ui.update(
                        &[iced::Event::Mouse(event)],
                        mouse::Cursor::Available(position),
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    let observed = inspect(&mut ui, &renderer, &state).scroll.unwrap();
                    eprintln!(
                        "FORM_DRAG phase={phase} cursor={position:?} statuses={statuses:?} messages={messages:?} geometry={observed:?}"
                    );
                    assert!(messages.is_empty(), "drag must not activate a form action");
                    if matches!(phase, "press" | "held-move") {
                        assert_eq!(statuses, [iced::event::Status::Captured]);
                    } else {
                        // Stock Scrollable releases its grab without capturing
                        // ButtonReleased; later motion must not keep dragging.
                        assert_eq!(statuses, [iced::event::Status::Ignored]);
                    }
                    if phase == "unpressed-move" {
                        assert_eq!(observed.2.y, maximum, "release must end the thumb grab");
                    }
                }
            } else {
                let steps = (maximum / viewport.height).ceil() as usize + 2;
                assert!(steps <= 24, "bounded long-form fixture");
                for step in 0..steps {
                    let prior = inspect(&mut ui, &renderer, &state).scroll.unwrap().2.y;
                    if prior == maximum {
                        break;
                    }
                    let event = keyboard::tests::page_key(true, iced::keyboard::Modifiers::empty());
                    let mut messages = Vec::new();
                    let (_, statuses) = ui.update(
                        std::slice::from_ref(&event),
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert_eq!(statuses.len(), 1);
                    let routed = key_event(event, statuses[0], iced::window::Id::unique());
                    eprintln!(
                        "FORM_PAGE focus={focused} step={step} statuses={statuses:?} messages={messages:?} subscription={routed:?} prior={prior}"
                    );
                    assert!(
                        messages.is_empty(),
                        "paging must not activate or edit the form"
                    );
                    assert!(
                        routed.as_ref().is_none_or(|message| matches!(
                            message,
                            Message::PageConfirmation(true)
                        ))
                    );
                    let cache = ui.into_cache();
                    let task = routed.map(|message| update(&mut state, message));
                    ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    if let Some(task) = task {
                        apply_focus_task(&mut ui, &renderer, task);
                    }
                    let moved = inspect(&mut ui, &renderer, &state).scroll.unwrap().2.y;
                    eprintln!(
                        "FORM_PAGE_RESULT focus={focused} step={step} previous={prior} moved={moved} maximum={maximum}"
                    );
                    if moved <= prior {
                        failures.push(format!("{focused}: actual PageDown did not advance: status={statuses:?}, prior={prior}, moved={moved}"));
                        break;
                    }
                    assert!(moved - prior <= viewport.height + 1.0);
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::new(focused)]);
                }
            }
            let final_view = inspect(&mut ui, &renderer, &state);
            let (_, _, tail) = final_view.scroll.unwrap();
            let identity = final_view.identity_bounds.unwrap();
            eprintln!(
                "FORM_TAIL input={input} viewport={viewport:?} content={content:?} offset={tail:?} identity={identity:?}"
            );
            if tail.y != maximum {
                failures.push(format!(
                    "{input}: tail not reached: offset={}, maximum={maximum}",
                    tail.y
                ));
            } else {
                assert!(identity.y - tail.y >= viewport.y - 1.0);
                assert!(
                    identity.y + identity.height - tail.y <= viewport.y + viewport.height + 1.0
                );
            }
            drop(ui);
            assert_eq!(
                (
                    state.draft_name,
                    state.draft_groups,
                    state.draft_path,
                    state.draft_account_id,
                    state.form_generation,
                    state.sets
                ),
                before,
            );
            assert!(state.creating && !state.busy && state.form_operation.is_none());
        }
        assert!(
            failures.is_empty(),
            "actual input routes failed: {failures:#?}"
        );
    }

    #[test]
    fn empty_page_keys_reach_long_errors_without_changing_focus_or_retry_state() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;

        #[derive(Default)]
        struct Probe(Vec<(Option<Id>, Rectangle, Rectangle, Vector)>);
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.0.push((id.cloned(), bounds, content, translation));
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Probe {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            assert_eq!(
                probe.0.len(),
                1,
                "the empty page has exactly one scroll area"
            );
            probe
        }

        let mut renderer = focus_test_renderer();
        for size in [Size::new(560.0, 480.0), Size::new(1180.0, 760.0)] {
            for failure in ["initial", "offline", "cached-online"] {
                let (mut state, _) = boot();
                drop(update(&mut state, Message::Resized(size.width)));
                let error = if failure == "offline" {
                    format!(
                        "Provider unavailable:\n{}\n{}",
                        "Failure detail: the configured provider could not be reached; open Centeral and retry.\n"
                            .repeat(128),
                        "unbroken-failure-token".repeat(192)
                    )
                } else {
                    format!(
                        "Saved folders could not be loaded:\n{}",
                        "Failure detail: a long nested folder could not be read; restore access and retry.\n"
                            .repeat(128)
                    )
                };
                if failure == "initial" {
                    drop(update(&mut state, Message::Loaded(Err(error.clone()))));
                } else {
                    let online = failure == "cached-online";
                    drop(update(
                        &mut state,
                        Message::Loaded(Ok(Loaded {
                            pending: Ok(Vec::new()),
                            account_id: online.then(|| "account-a".into()),
                            sets: vec![],
                            groups: vec![],
                            available: vec![],
                            online,
                            error: (!online).then(|| error.clone()),
                        })),
                    ));
                    if online {
                        drop(update(&mut state, Message::Refresh));
                        drop(update(&mut state, Message::Loaded(Err(error.clone()))));
                    }
                }
                assert!(state.sets.is_empty() && state.selected.is_none());
                assert!(!state.creating && state.account_review.is_none());
                assert!(!state.busy && !state.discovering);
                assert_eq!(state.online, failure == "cached-online");
                assert_eq!(state.notice.as_deref(), Some(error.as_str()));
                let before = (
                    state.account_id.clone(),
                    state.selected.clone(),
                    state.sets.clone(),
                    state.notice.clone(),
                    state.action_error.clone(),
                    (state.busy, state.syncing, state.discovering, state.online),
                    (state.creating, state.form_generation, state.form_operation),
                );
                let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
                apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-refresh"));
                let initial = inspect(&mut ui, &renderer);
                let (_, viewport, content, offset) = initial.0[0].clone();
                assert!(viewport.height > 0.0);
                assert!(viewport.y >= 0.0 && viewport.y + viewport.height <= size.height + 0.5);
                assert!(
                    content.height > viewport.height * 3.0,
                    "the diagnostic must span several otherwise unreachable pages"
                );
                assert_eq!(offset.y, 0.0);
                assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-refresh")]);
                for down in [true, false] {
                    let mut checked_boundary = false;
                    for _ in 0..128 {
                        let prior_geometry = inspect(&mut ui, &renderer).0[0].clone();
                        let prior = prior_geometry.3.y;
                        let at_boundary = if down {
                            prior == (content.height - viewport.height).round()
                        } else {
                            prior == 0.0
                        };
                        let event =
                            keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty());
                        let mut messages = Vec::new();
                        let (_, statuses) = ui.update(
                            std::slice::from_ref(&event),
                            mouse::Cursor::Unavailable,
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut messages,
                        );
                        assert!(
                            messages.is_empty(),
                            "paging must not activate a retry or add action"
                        );
                        assert_eq!(statuses, [iced::event::Status::Ignored]);
                        let message = key_event(event, statuses[0], iced::window::Id::unique())
                            .expect("the real ignored Page key reaches the subscription");
                        let cache = ui.into_cache();
                        let task = update(&mut state, message);
                        assert_eq!(
                            task.units(),
                            1,
                            "empty-page paging must emit a scroll operation"
                        );
                        ui = TestUi::build(view(&state), size, cache, &mut renderer);
                        apply_focus_task(&mut ui, &renderer, task);
                        let current = inspect(&mut ui, &renderer);
                        let (id, bounds, contents, translated) = &current.0[0];
                        assert_eq!(id.as_ref(), Some(&Id::from("sync-empty-details")));
                        let maximum = (contents.height - bounds.height).round();
                        assert_eq!((*bounds, *contents), (prior_geometry.1, prior_geometry.2));
                        let requested_delta = if down {
                            prior_geometry.1.height
                        } else {
                            -prior_geometry.1.height
                        };
                        let observed_delta = translated.y - prior;
                        let excess = observed_delta.abs() - requested_delta.abs();
                        if excess > 0.5 {
                            eprintln!(
                                "page quantization: case={failure} window={size:?} down={down} before_viewport={:?} after_viewport={bounds:?} before_content={:?} after_content={contents:?} before_translation={:?} after_translation={translated:?} requested_delta={requested_delta:?} observed_delta={observed_delta:?} excess={excess:?}",
                                prior_geometry.1, prior_geometry.2, prior_geometry.3
                            );
                        }
                        assert!(translated.y >= 0.0 && translated.y <= maximum);
                        // The operation requests an unrounded viewport, while
                        // Iced reports each endpoint rounded to a logical pixel.
                        // Subtracting two rounded endpoints can add up to one pixel.
                        if down {
                            if prior < maximum {
                                assert!(translated.y > prior);
                                assert!(
                                    translated.y - prior <= bounds.height + 1.0,
                                    "oversized PageDown: requested={requested_delta:?} observed={observed_delta:?} excess={excess:?}"
                                );
                            } else {
                                assert_eq!(
                                    translated.y, prior,
                                    "PageDown stays at the lower bound"
                                );
                            }
                        } else if prior > 0.0 {
                            assert!(translated.y < prior);
                            assert!(
                                prior - translated.y <= bounds.height + 1.0,
                                "oversized PageUp: requested={requested_delta:?} observed={observed_delta:?} excess={excess:?}"
                            );
                        } else {
                            assert_eq!(translated.y, 0.0, "PageUp stays at the upper bound");
                        }
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-refresh")]);
                        if at_boundary {
                            checked_boundary = true;
                            break;
                        }
                    }
                    assert!(
                        checked_boundary,
                        "reach the boundary and exercise one extra Page key"
                    );
                    let current = inspect(&mut ui, &renderer);
                    let (_, bounds, contents, translated) = &current.0[0];
                    assert_eq!(
                        translated.y,
                        if down {
                            (contents.height - bounds.height).round()
                        } else {
                            0.0
                        }
                    );
                }
                let messages = press_enter(&mut ui, &mut renderer);
                assert!(matches!(messages.as_slice(), [Message::Refresh]));
                drop(ui);
                assert_eq!(
                    (
                        state.account_id.clone(),
                        state.selected.clone(),
                        state.sets.clone(),
                        state.notice.clone(),
                        state.action_error.clone(),
                        (state.busy, state.syncing, state.discovering, state.online),
                        (state.creating, state.form_generation, state.form_operation),
                    ),
                    before
                );
            }
        }
    }

    #[test]
    fn failed_discovery_completes_loading_and_preserves_retry_state() {
        let (mut state, _) = boot();
        drop(update(
            &mut state,
            Message::Loaded(Err("Cannot load folders".into())),
        ));
        assert!(!state.busy && !state.discovering && !state.online);
        assert_eq!(state.notice.as_deref(), Some("Cannot load folders"));

        drop(update(&mut state, Message::Refresh));
        assert!(state.busy && state.discovering);
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets.clear();
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        assert!(!state.busy && !state.discovering && state.online);
        let account = state.account_id.clone();

        drop(update(&mut state, Message::Tick));
        assert!(state.busy && state.discovering && state.online);
        drop(complete_background_discovery(
            &mut state,
            Err("Cannot reload folders".into()),
            Instant::now(),
        ));
        assert!(!state.busy && !state.discovering && state.online);
        assert_eq!(state.account_id, account);
        assert_eq!(state.notice.as_deref(), Some("Cannot reload folders"));
    }

    #[test]
    fn empty_actions_keep_focus_during_discovery_without_retargeting_activation() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};

        #[derive(Default)]
        struct Probe {
            controls: Vec<(Id, Rectangle)>,
            viewport: Option<Rectangle>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push((id.clone(), bounds));
                }
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                _: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&Id::from("sync-empty-details")) {
                    self.viewport = Some(bounds);
                }
            }
        }
        fn probe(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Probe {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            probe
        }

        let mut renderer = focus_test_renderer();
        let empty = |online: bool, notice: bool| Loaded {
            pending: Ok(Vec::new()),
            account_id: online.then(|| "account-a".into()),
            sets: vec![],
            groups: vec![],
            available: vec![],
            online,
            error: notice.then(|| "Saved folders could not be reloaded".into()),
        };
        for size in [Size::new(560.0, 480.0), Size::new(1180.0, 760.0)] {
            for online in [false, true] {
                for notice in [false, true] {
                    for primary in [false, true] {
                        let (mut state, _) = boot();
                        assert!(state.busy && state.discovering && !state.online);
                        state.width = size.width;
                        drop(update(
                            &mut state,
                            Message::Loaded(Ok(empty(online, notice))),
                        ));
                        assert!(!state.busy && !state.discovering);
                        let adds = primary == online;
                        let id = format!(
                            "sync-empty-{}:{}",
                            if primary { "primary" } else { "secondary" },
                            if adds { "add" } else { "refresh" },
                        );
                        let mut ui =
                            TestUi::build(view(&state), size, Default::default(), &mut renderer);
                        let mounted = probe(&mut ui, &renderer);
                        let viewport = mounted.viewport.expect("named empty-page scroll viewport");
                        let primary_id = Id::from(if online {
                            "sync-empty-primary:add"
                        } else {
                            "sync-empty-primary:refresh"
                        });
                        let (_, primary_bounds) = mounted
                            .controls
                            .iter()
                            .find(|(id, _)| id == &primary_id)
                            .expect("visible primary action");
                        assert!(primary_bounds.width > 0.0 && primary_bounds.height > 0.0);
                        assert!(
                            (primary_bounds.center_x() - viewport.center_x()).abs() <= 1.0,
                            "the visible primary action is centered in the actual scroll viewport: action={primary_bounds:?} viewport={viewport:?}"
                        );
                        assert!(primary_bounds.x >= viewport.x - 1.0);
                        assert!(
                            primary_bounds.x + primary_bounds.width
                                <= viewport.x + viewport.width + 1.0
                        );
                        let retry = Id::from("sync-empty-secondary:refresh");
                        assert_eq!(
                            mounted.controls.iter().any(|(id, _)| id == &retry),
                            online && notice,
                            "clean Ready omits the body retry; a cached-online error retains it"
                        );
                        if online && !notice && !primary {
                            apply_focus_task(&mut ui, &renderer, keyboard::focus(id));
                            assert!(focused_ids(&mut ui, &renderer).is_empty());
                            assert!(press_enter(&mut ui, &mut renderer).is_empty());
                            continue;
                        }
                        apply_focus_task(&mut ui, &renderer, keyboard::focus(id.clone()));
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
                        let cache = ui.into_cache();

                        drop(update(&mut state, Message::Tick));
                        assert!(state.busy && state.syncing && state.discovering);
                        assert_eq!(state.online, online, "checking preserves the last result");
                        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
                        let messages = press_enter(&mut ui, &mut renderer);
                        if adds {
                            assert!(matches!(messages.as_slice(), [Message::Add]));
                        } else {
                            assert!(messages.is_empty(), "refresh remains serialized");
                        }
                        let cache = ui.into_cache();

                        drop(complete_background_discovery(
                            &mut state,
                            Ok(empty(online, notice)),
                            Instant::now(),
                        ));
                        assert!(!state.busy && !state.discovering);
                        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
                        let messages = press_enter(&mut ui, &mut renderer);
                        assert_eq!(messages.len(), 1);
                        assert!(matches!(
                            (&messages[0], adds),
                            (Message::Add, true) | (Message::Refresh, false)
                        ));
                        let cache = ui.into_cache();

                        drop(update(&mut state, Message::Tick));
                        let cache =
                            TestUi::build(view(&state), size, cache, &mut renderer).into_cache();
                        drop(complete_background_discovery(
                            &mut state,
                            Ok(empty(!online, notice)),
                            Instant::now(),
                        ));
                        assert!(!state.discovering);
                        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                        assert!(
                            focused_ids(&mut ui, &renderer).is_empty(),
                            "a changed Add/Refresh role cannot inherit the old action's focus"
                        );
                        assert!(press_enter(&mut ui, &mut renderer).is_empty());
                    }
                }
            }

            // A failed background reload retains the last online snapshot.
            // Its body retry may disappear on recovery without taking focus.
            for focused in [
                "sync-empty-primary:add",
                "sync-refresh",
                "sync-empty-secondary:refresh",
            ] {
                for backwards in [false, true] {
                    let (mut state, _) = boot();
                    state.width = size.width;
                    drop(update(&mut state, Message::Loaded(Ok(empty(true, false)))));
                    let retains_control = focused != "sync-empty-secondary:refresh";
                    let mut ui =
                        TestUi::build(view(&state), size, Default::default(), &mut renderer);
                    if retains_control {
                        apply_focus_task(&mut ui, &renderer, keyboard::focus(focused));
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(focused)]);
                    } else {
                        assert!(focused_ids(&mut ui, &renderer).is_empty());
                    }
                    let cache = ui.into_cache();
                    drop(update(&mut state, Message::Tick));
                    let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    if retains_control {
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(focused)]);
                    } else {
                        assert!(focused_ids(&mut ui, &renderer).is_empty());
                    }
                    let cache = ui.into_cache();
                    drop(complete_background_discovery(
                        &mut state,
                        Err("Cannot reload folders".into()),
                        Instant::now(),
                    ));
                    assert!(state.online && state.notice.is_some());
                    let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    if retains_control {
                        assert_eq!(
                            focused_ids(&mut ui, &renderer),
                            [Id::from(focused)],
                            "inserting a retry must not reset or take the existing focus"
                        );
                    } else {
                        assert!(focused_ids(&mut ui, &renderer).is_empty());
                        apply_focus_task(&mut ui, &renderer, keyboard::focus(focused));
                    }
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(focused)]);
                    let cache = ui.into_cache();
                    drop(update(&mut state, Message::Tick));
                    let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(focused)]);
                    let cache = ui.into_cache();
                    drop(complete_background_discovery(
                        &mut state,
                        Ok(empty(true, false)),
                        Instant::now(),
                    ));
                    let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                    let controls = probe(&mut ui, &renderer).controls;
                    assert!(
                        !controls
                            .iter()
                            .any(|(id, _)| id == &Id::from("sync-empty-secondary:refresh"))
                    );
                    if focused != "sync-empty-secondary:refresh" {
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(focused)]);
                        continue;
                    }
                    assert!(focused_ids(&mut ui, &renderer).is_empty());
                    assert!(press_enter(&mut ui, &mut renderer).is_empty());
                    use iced::keyboard::{self as keys, key};
                    let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                        key: keys::Key::Named(key::Named::Tab),
                        modified_key: keys::Key::Named(key::Named::Tab),
                        physical_key: key::Physical::Code(key::Code::Tab),
                        location: keys::Location::Standard,
                        modifiers: if backwards {
                            keys::Modifiers::SHIFT
                        } else {
                            keys::Modifiers::empty()
                        },
                        text: None,
                        repeat: false,
                    });
                    let mut messages = Vec::new();
                    let (_, statuses) = ui.update(
                        std::slice::from_ref(&event),
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert!(messages.is_empty());
                    assert_eq!(statuses, [iced::event::Status::Captured]);
                    assert!(
                        key_event(event, statuses[0], iced::window::Id::unique()).is_none(),
                        "synchronous Tab must not queue a second focus move"
                    );
                    let expected = if backwards {
                        &controls.last().unwrap().0
                    } else {
                        &controls.first().unwrap().0
                    };
                    assert_eq!(
                        focused_ids(&mut ui, &renderer).as_slice(),
                        std::slice::from_ref(expected)
                    );
                    assert_ne!(expected, &Id::from("sync-empty-secondary:refresh"));
                }
            }
        }
    }

    fn settle_foreground_error(
        state: &mut State,
        mut cache: iced_runtime::user_interface::Cache,
        renderer: &mut iced::Renderer,
        size: Size,
    ) -> iced_runtime::user_interface::Cache {
        let mut quiet = false;
        for _ in 0..8 {
            let mut ui = TestUi::build(view(state), size, cache, renderer);
            let actual_theme = theme(state);
            ui.draw(
                renderer,
                &actual_theme,
                &renderer::Style {
                    text_color: actual_theme.palette().text,
                },
                mouse::Cursor::Unavailable,
            );
            let mut messages = Vec::new();
            ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            cache = ui.into_cache();
            if messages.is_empty() {
                if quiet {
                    return cache;
                }
                quiet = true;
                continue;
            }
            quiet = false;
            let mut tasks = Vec::new();
            for message in messages {
                assert!(matches!(
                    message,
                    Message::ActionErrorContentResized(_)
                        | Message::ActionErrorViewportResized(_)
                        | Message::ActionErrorScrolled(_, _, _)
                ));
                let task = update(state, message);
                if task.units() > 0 {
                    tasks.push(task);
                }
            }
            // Like the runtime, rebuild once after the whole measurement batch
            // before running the resulting widget operations.
            if !tasks.is_empty() {
                let mut ui = TestUi::build(view(state), size, cache, renderer);
                for task in tasks {
                    apply_focus_task(&mut ui, renderer, task);
                }
                cache = ui.into_cache();
            }
        }
        panic!("foreground error geometry must settle without scheduling background work");
    }

    #[test]
    fn foreground_error_replacement_cancels_pointer_press_without_losing_focus() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Focusable;

        struct Bounds {
            id: Id,
            bounds: Option<Rectangle>,
        }
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if id == Some(&self.id) {
                    self.bounds = Some(bounds);
                }
            }
        }

        fn pointer(
            ui: &mut TestUi<'_>,
            renderer: &mut iced::Renderer,
            cursor: mouse::Cursor,
            pressed: bool,
        ) -> Vec<Message> {
            let event = if pressed {
                mouse::Event::ButtonPressed(mouse::Button::Left)
            } else {
                mouse::Event::ButtonReleased(mouse::Button::Left)
            };
            let mut messages = Vec::new();
            ui.update(
                &[iced::Event::Mouse(event)],
                cursor,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages
        }

        let mut renderer = focus_test_renderer();
        for action in ["down", "dismiss"] {
            let (mut state, initial) = boot();
            drop(initial);
            state.width = 560.0;
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            // Inject only the own-app completion: no folder opener or filesystem work runs.
            let path = PathBuf::from("/qa-owned/folder");
            let failure = "The folder opener is unavailable. ".repeat(48);
            let reset = update(
                &mut state,
                Message::FolderOpened(path.clone(), Err(failure.clone())),
            );
            let error = state.action_error.clone().unwrap();
            let previous_generation = state.action_error_generation;
            let id = Id::from(if action == "dismiss" {
                format!("sync-dismiss-error:{error}")
            } else {
                format!("sync-error-down:{error}")
            });
            let size = Size::new(560.0, 480.0);
            let cache =
                settle_foreground_error(&mut state, Default::default(), &mut renderer, size);
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, reset);
            let mut probe = Bounds {
                id: id.clone(),
                bounds: None,
            };
            ui.operate(&renderer, &mut probe);
            let bounds = probe
                .bounds
                .expect("the tested action is enabled and visible");
            assert!(bounds.width > 0.0 && bounds.height > 0.0);
            let cursor = mouse::Cursor::Available(iced::Point::new(
                bounds.x + bounds.width / 2.0,
                bounds.y + bounds.height / 2.0,
            ));
            assert!(pointer(&mut ui, &mut renderer, cursor, true).is_empty());
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&id)
            );
            let cache = ui.into_cache();

            let reset = update(&mut state, Message::FolderOpened(path, Err(failure)));
            assert_eq!(state.action_error.as_deref(), Some(error.as_str()));
            let generation = state.action_error_generation;
            assert_ne!(generation, previous_generation);
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, reset);
            let cache = ui.into_cache();
            let cache = settle_foreground_error(&mut state, cache, &mut renderer, size);
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&id)
            );
            assert!(
                pointer(&mut ui, &mut renderer, cursor, false).is_empty(),
                "{action}: an old press cannot activate a newer identical failure"
            );
            assert_eq!(focused_ids(&mut ui, &renderer), [id]);

            // A fresh press survives an unchanged-occurrence rebuild and still activates.
            assert!(pointer(&mut ui, &mut renderer, cursor, true).is_empty());
            let cache = ui.into_cache();
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let fresh = pointer(&mut ui, &mut renderer, cursor, false);
            let keyboard = press_enter(&mut ui, &mut renderer);
            for messages in [&fresh, &keyboard] {
                match (action, messages.as_slice()) {
                    ("dismiss", [Message::DismissActionError(current, ticket)])
                    | ("down", [Message::ScrollActionError(current, true, ticket)]) => {
                        assert_eq!(current, &error);
                        assert_eq!(*ticket, generation);
                    }
                    _ => panic!("{action}: fresh activation must own the current occurrence"),
                }
            }
            let cache = ui.into_cache();
            let task = update(&mut state, fresh.into_iter().next().unwrap());
            if action == "dismiss" {
                assert!(state.action_error.is_none());
            } else {
                assert_eq!(state.action_error.as_deref(), Some(error.as_str()));
                assert!(task.units() > 0);
                let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
            }
        }
    }

    #[test]
    fn foreground_error_identical_retries_reject_stale_callbacks_and_tasks() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;

        struct OffsetProbe {
            id: Id,
            y: Option<f32>,
        }
        impl Operation for OffsetProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                _: Rectangle,
                _: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == Some(&self.id) {
                    self.y = Some(offset.y);
                }
            }
        }
        fn offset(ui: &mut TestUi<'_>, renderer: &iced::Renderer, generation: u64) -> f32 {
            let mut probe = OffsetProbe {
                id: action_error_scroll_id(generation).into(),
                y: None,
            };
            ui.operate(renderer, &mut probe);
            probe.y.expect("the current failure remains scrollable")
        }

        let (mut state, initial) = boot();
        drop(initial);
        state.width = 560.0;
        drop(update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        ));
        let error = "An opener failure with enough detail to require scrolling. ".repeat(24);
        let stale_reset = set_action_error(&mut state, error.clone());
        let old_generation = state.action_error_generation;
        let size = Size::new(560.0, 480.0);
        let mut renderer = focus_test_renderer();
        let cache = settle_foreground_error(&mut state, Default::default(), &mut renderer, size);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-error-down:{error}")),
        );
        let stale_scroll = press_enter(&mut ui, &mut renderer).remove(0);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-dismiss-error:{error}")),
        );
        let stale_dismiss = press_enter(&mut ui, &mut renderer).remove(0);
        let cache = ui.into_cache();
        // A task admitted before replacement must also retain its old target.
        let stale_scroll_task = update(&mut state, stale_scroll.clone());
        assert!(stale_scroll_task.units() > 0);

        let reset = set_action_error(&mut state, error.clone());
        let generation = state.action_error_generation;
        assert_ne!(generation, old_generation);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, reset);
        assert_eq!(offset(&mut ui, &renderer, generation), 0.0);
        let cache = ui.into_cache();
        let before = format!("{:?}", state.action_error_scroll);
        for stale in [
            stale_dismiss,
            stale_scroll,
            Message::ActionErrorScrolled(error.clone(), 9999.0, old_generation),
        ] {
            assert_eq!(update(&mut state, stale).units(), 0);
            assert_eq!(state.action_error.as_deref(), Some(error.as_str()));
            assert_eq!(format!("{:?}", state.action_error_scroll), before);
        }

        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-error-down:{error}")),
        );
        let current_scroll = press_enter(&mut ui, &mut renderer).remove(0);
        let cache = ui.into_cache();
        let task = update(&mut state, current_scroll);
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, task);
        let current_offset = offset(&mut ui, &renderer, generation);
        assert!(current_offset > 0.0);
        apply_focus_task(&mut ui, &renderer, stale_scroll_task);
        assert_eq!(offset(&mut ui, &renderer, generation), current_offset);
        apply_focus_task(&mut ui, &renderer, stale_reset);
        assert_eq!(offset(&mut ui, &renderer, generation), current_offset);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-dismiss-error:{error}")),
        );
        let current_dismiss = press_enter(&mut ui, &mut renderer).remove(0);
        let cache = ui.into_cache();
        drop(update(
            &mut state,
            Message::ActionErrorScrolled(error, current_offset, generation),
        ));
        assert_eq!(state.action_error_scroll.y, current_offset);
        drop(update(&mut state, current_dismiss));
        assert!(state.action_error.is_none());
        assert_eq!(state.action_error_scroll, ActionErrorScroll::default());
        drop(cache);
    }

    #[test]
    fn foreground_error_banner_preserves_view_focus_and_dismisses_only_its_error() {
        use iced::advanced::widget::Id;
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for page in ["empty", "detail", "create", "review"] {
                let (mut state, _) = boot();
                state.width = width;
                let mut loaded = existing_space_outcome().loaded;
                if page == "empty" {
                    loaded.sets.clear();
                } else if page == "review" {
                    loaded.sets[0].account_id = None;
                }
                drop(update(&mut state, Message::Loaded(Ok(loaded))));
                if page == "create" {
                    drop(update(&mut state, Message::Add));
                    drop(update(
                        &mut state,
                        Message::DraftName("Unsaved draft".into()),
                    ));
                    state.form_error = Some("Keep draft validation".into());
                } else if page == "review" {
                    let review = AccountConfirmation {
                        set: state.sets[0].clone(),
                        account_id: "account-a".into(),
                    };
                    drop(update(&mut state, Message::ReviewAccount(review)));
                }
                state.notice = Some("Background status".into());
                let draft = state.draft_name.clone();
                let form_error = state.form_error.clone();
                let original_id = match page {
                    "empty" => "sync-empty-primary:add".into(),
                    "create" => "sync-name".into(),
                    "review" => "sync-account-cancel".into(),
                    _ => open_folder_control_id(&state.sets[0]),
                };
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(&mut ui, &renderer, keyboard::focus(original_id.clone()));
                let cache = ui.into_cache();

                drop(update(
                    &mut state,
                    Message::FolderOpened("first-folder".into(), Err("Opener unavailable".into())),
                ));
                let first = state.action_error.clone().unwrap();
                let mut ui = test_ui(&state, cache, &mut renderer);
                assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(original_id)]);
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus(format!("sync-dismiss-error:{first}")),
                );
                let mut messages = press_enter(&mut ui, &mut renderer);
                assert_eq!(messages.len(), 1);
                let stale_dismissal = messages.remove(0);
                assert!(
                    matches!(&stale_dismissal, Message::DismissActionError(error, _) if error == &first)
                );
                let cache = ui.into_cache();

                drop(update(
                    &mut state,
                    Message::FolderOpened("second-folder".into(), Err("Different failure".into())),
                ));
                let latest = state.action_error.clone().unwrap();
                drop(update(&mut state, stale_dismissal));
                assert_eq!(state.action_error.as_deref(), Some(latest.as_str()));
                let mut ui = test_ui(&state, cache, &mut renderer);
                assert!(focused_ids(&mut ui, &renderer).is_empty());
                assert!(press_enter(&mut ui, &mut renderer).is_empty());
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus(format!("sync-dismiss-error:{latest}")),
                );
                let mut messages = press_enter(&mut ui, &mut renderer);
                assert_eq!(messages.len(), 1);
                let cache = ui.into_cache();
                let task = update(&mut state, messages.remove(0));
                assert!(state.action_error.is_none());
                assert_eq!(state.notice.as_deref(), Some("Background status"));
                assert_eq!(state.draft_name, draft);
                assert_eq!(state.form_error, form_error);
                let mut ui = test_ui(&state, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-refresh")]);
                assert!(matches!(
                    press_enter(&mut ui, &mut renderer).as_slice(),
                    [Message::Refresh]
                ));
            }
        }
    }

    #[test]
    fn foreground_errors_remain_visible_and_keyboard_scrollable_on_short_pages() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};

        #[derive(Default)]
        struct Probe {
            feedback_id: Option<Id>,
            pending_scroll: bool,
            depth: usize,
            scrolls: Vec<(Option<Id>, Rectangle, Rectangle, Vector)>,
            controls: Vec<(Id, Rectangle, usize)>,
            paging_labels: Vec<(String, Rectangle)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let nested = std::mem::take(&mut self.pending_scroll);
                self.depth += usize::from(nested);
                visit(self);
                self.depth -= usize::from(nested);
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending_scroll = true;
                self.scrolls
                    .push((id.cloned(), bounds, content, translation));
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push((id.clone(), bounds, self.depth));
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if matches!(value, "Scroll up" | "Scroll down") {
                    self.paging_labels.push((value.to_owned(), bounds));
                }
            }
        }
        fn observe(ui: &mut TestUi<'_>, renderer: &iced::Renderer, generation: u64) -> Probe {
            let mut probe = Probe {
                feedback_id: Some(action_error_scroll_id(generation).into()),
                ..Probe::default()
            };
            ui.operate(renderer, &mut probe);
            probe
        }
        fn page_offsets(probe: &Probe) -> Vec<Vector> {
            probe
                .scrolls
                .iter()
                .filter(|(id, _, _, _)| id.as_ref() != probe.feedback_id.as_ref())
                .map(|(_, _, _, offset)| *offset)
                .collect()
        }
        fn feedback(probe: &Probe) -> (Rectangle, Rectangle, Vector) {
            let (_, bounds, content, offset) = probe
                .scrolls
                .iter()
                .find(|(id, _, _, _)| id.as_ref() == probe.feedback_id.as_ref())
                .expect("the error has its own scrollable");
            (*bounds, *content, *offset)
        }
        fn assert_visible(probe: &Probe, error: &str) {
            let (bounds, content, _) = feedback(probe);
            assert!(bounds.height > 0.0 && bounds.height <= 48.5);
            assert!(bounds.y >= 0.0 && bounds.y + bounds.height <= 480.5);
            if content.height > bounds.height {
                assert_eq!(
                    probe
                        .paging_labels
                        .iter()
                        .map(|(label, _)| label.as_str())
                        .collect::<Vec<_>>(),
                    ["Scroll up", "Scroll down"],
                );
                let dismiss = probe
                    .controls
                    .iter()
                    .find(|(id, _, _)| id == &Id::from(format!("sync-dismiss-error:{error}")))
                    .expect("Dismiss remains available")
                    .1;
                for (_, label_bounds) in &probe.paging_labels {
                    assert!(
                        label_bounds.height > 0.0 && label_bounds.height <= 18.0,
                        "each paging label must remain on one line"
                    );
                    assert!(label_bounds.x >= bounds.x);
                    assert!(label_bounds.x + label_bounds.width <= dismiss.x - 8.0);
                }
            } else {
                assert!(
                    probe.paging_labels.is_empty(),
                    "fitting errors have no paging labels"
                );
            }
            for prefix in ["sync-error-up", "sync-error-down", "sync-dismiss-error"] {
                let id = Id::from(format!("{prefix}:{error}"));
                let Some((_, bounds, depth)) =
                    probe.controls.iter().find(|(current, _, _)| current == &id)
                else {
                    assert_ne!(prefix, "sync-dismiss-error", "Dismiss remains available");
                    continue;
                };
                assert_eq!(
                    *depth, 0,
                    "feedback controls must not be clipped by a page scroll"
                );
                assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= 560.5);
                assert!(bounds.y >= 0.0 && bounds.y + bounds.height <= 480.5);
            }
        }

        let mut renderer = focus_test_renderer();
        for page in ["detail-open", "detail-remove", "create", "review"] {
            let (mut state, _) = boot();
            state.width = 560.0;
            let mut loaded = existing_space_outcome().loaded;
            if page == "review" {
                loaded.sets[0].account_id = None;
                loaded.sets[0].local_root = PathBuf::from("long-folder/".repeat(80));
            }
            drop(update(&mut state, Message::Loaded(Ok(loaded))));
            let original_id = if page == "create" {
                drop(update(&mut state, Message::Add));
                drop(update(
                    &mut state,
                    Message::DraftName("Retain this draft".into()),
                ));
                state.draft_available_groups = (0..24)
                    .map(|n| {
                        let mut group = admin_group(&format!("group-{n}"), "account-a");
                        group.name = format!("Group {n}");
                        group
                    })
                    .collect();
                "share-group:group-23".to_string()
            } else if page == "review" {
                let review = AccountConfirmation {
                    set: state.sets[0].clone(),
                    account_id: "account-a".into(),
                };
                drop(update(&mut state, Message::ReviewAccount(review)));
                "sync-account-cancel".to_string()
            } else {
                open_folder_control_id(&state.sets[0])
            };
            let draft = state.draft_name.clone();
            let mut ui = TestUi::build(
                view(&state),
                Size::new(560.0, 480.0),
                Default::default(),
                &mut renderer,
            );
            apply_focus_task(&mut ui, &renderer, keyboard::focus(original_id.clone()));
            if page == "review" {
                // The review text is independently scrollable while its action
                // controls stay fixed. Simulate a user already at its far end.
                struct ScrollPage;
                impl Operation for ScrollPage {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn scrollable(
                        &mut self,
                        _: Option<&Id>,
                        _: Rectangle,
                        _: Rectangle,
                        _: Vector,
                        state: &mut dyn Scrollable,
                    ) {
                        state.scroll_to(scrollable::AbsoluteOffset {
                            x: None,
                            y: Some(100000.0),
                        });
                    }
                }
                ui.operate(&renderer, &mut ScrollPage);
            }
            let before = observe(&mut ui, &renderer, state.action_error_generation);
            assert!(
                page_offsets(&before).iter().any(|offset| offset.y > 0.0),
                "fixture must actually be scrolled: {page}"
            );
            let cache = ui.into_cache();
            if page == "detail-remove" {
                let reviewed = state.sets[0].clone();
                drop(update(&mut state, Message::Remove(reviewed)));
                assert!(state.busy && state.operation_label.is_some());
            }
            let long = if page == "detail-open" {
                // A lone unbroken token must wrap, not clip to one visual line.
                "x".repeat(4096)
            } else {
                (0..40)
                    .map(|n| format!("Failure detail {n}: {}\n", "text ".repeat(12)))
                    .collect::<String>()
            };
            let task = if page == "detail-remove" {
                update(&mut state, Message::Removed(Err(long.clone())))
            } else {
                update(
                    &mut state,
                    Message::FolderOpened("folder".into(), Err(long.clone())),
                )
            };
            let error = state.action_error.clone().unwrap();
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let rebuilt_page =
                page_offsets(&observe(&mut ui, &renderer, state.action_error_generation));
            apply_focus_task(&mut ui, &renderer, task);
            let cache = ui.into_cache();
            let cache =
                settle_foreground_error(&mut state, cache, &mut renderer, Size::new(560.0, 480.0));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let shown = observe(&mut ui, &renderer, state.action_error_generation);
            assert_visible(&shown, &error);
            assert_eq!(feedback(&shown).2.y, 0.0);
            assert_eq!(page_offsets(&shown), rebuilt_page);
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(original_id.clone())]
            );
            assert_eq!(state.draft_name, draft);
            if page == "detail-remove" {
                assert!(!state.busy && state.operation_label.is_none() && !state.online);
            }

            // Traverse through actual keyboard focus and activate the public
            // controls. Scrolling the error must leave all page offsets alone.
            let down_id = Id::from(format!("sync-error-down:{error}"));
            for _ in 0..64 {
                if focused_ids(&mut ui, &renderer) == [down_id.clone()] {
                    break;
                }
                let cache = ui.into_cache();
                let task = update(&mut state, Message::MoveFocus(false));
                ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
            }
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&down_id),
            );
            // Keep the paging focus while an overflowing error reflows, both
            // before the Sensor messages arrive and after they have settled.
            for width in [1180.0, 560.0] {
                let size = Size::new(width, 480.0);
                let cache = ui.into_cache();
                let task = update(&mut state, Message::Resized(width));
                ui = TestUi::build(view(&state), size, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                let seen = observe(&mut ui, &renderer, state.action_error_generation);
                let (bounds, content, _) = feedback(&seen);
                assert!(content.height > bounds.height);
                assert_eq!(
                    seen.paging_labels
                        .iter()
                        .map(|(label, _)| label.as_str())
                        .collect::<Vec<_>>(),
                    ["Scroll up", "Scroll down"],
                );
                assert_eq!(
                    focused_ids(&mut ui, &renderer).as_slice(),
                    std::slice::from_ref(&down_id),
                );
                let cache = ui.into_cache();
                let cache = settle_foreground_error(&mut state, cache, &mut renderer, size);
                ui = TestUi::build(view(&state), size, cache, &mut renderer);
                let seen = observe(&mut ui, &renderer, state.action_error_generation);
                let (bounds, content, _) = feedback(&seen);
                assert!(content.height > bounds.height);
                assert_eq!(
                    seen.paging_labels
                        .iter()
                        .map(|(label, _)| label.as_str())
                        .collect::<Vec<_>>(),
                    ["Scroll up", "Scroll down"],
                );
                assert_eq!(
                    focused_ids(&mut ui, &renderer).as_slice(),
                    std::slice::from_ref(&down_id),
                );
            }
            let page_before_scroll =
                page_offsets(&observe(&mut ui, &renderer, state.action_error_generation));
            for _ in 0..128 {
                let seen = observe(&mut ui, &renderer, state.action_error_generation);
                let (bounds, content, offset) = feedback(&seen);
                if offset.y + bounds.height >= content.height - 0.5 {
                    break;
                }
                let mut messages = press_enter(&mut ui, &mut renderer);
                assert_eq!(messages.len(), 1);
                assert!(
                    matches!(&messages[0], Message::ScrollActionError(value, true, _) if value == &error)
                );
                let cache = ui.into_cache();
                let task = update(&mut state, messages.remove(0));
                ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                let cache = ui.into_cache();
                let cache = settle_foreground_error(
                    &mut state,
                    cache,
                    &mut renderer,
                    Size::new(560.0, 480.0),
                );
                ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
                assert_eq!(
                    page_offsets(&observe(&mut ui, &renderer, state.action_error_generation)),
                    page_before_scroll
                );
            }
            let bottom = observe(&mut ui, &renderer, state.action_error_generation);
            assert_visible(&bottom, &error);
            let (bounds, content, offset) = feedback(&bottom);
            assert!(
                offset.y > 0.0 && offset.y + bounds.height >= content.height - 0.5,
                "the complete long error must be reachable using only keyboard controls"
            );
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(format!("sync-error-down:{error}"))]
            );
            assert!(press_enter(&mut ui, &mut renderer).is_empty());
            apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(format!("sync-dismiss-error:{error}"))]
            );
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus(format!("sync-error-up:{error}")),
            );
            let mut messages = press_enter(&mut ui, &mut renderer);
            let cache = ui.into_cache();
            let task = update(&mut state, messages.remove(0));
            ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            let cache = ui.into_cache();
            let cache =
                settle_foreground_error(&mut state, cache, &mut renderer, Size::new(560.0, 480.0));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let raised = observe(&mut ui, &renderer, state.action_error_generation);
            assert!(feedback(&raised).2.y < offset.y);
            assert_eq!(page_offsets(&raised), page_before_scroll);

            for _ in 0..128 {
                if feedback(&observe(&mut ui, &renderer, state.action_error_generation))
                    .2
                    .y
                    == 0.0
                {
                    break;
                }
                let mut messages = press_enter(&mut ui, &mut renderer);
                assert!(matches!(
                    messages.as_slice(),
                    [Message::ScrollActionError(value, false, _)] if value == &error
                ));
                let cache = ui.into_cache();
                let task = update(&mut state, messages.remove(0));
                ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                let cache = ui.into_cache();
                let cache = settle_foreground_error(
                    &mut state,
                    cache,
                    &mut renderer,
                    Size::new(560.0, 480.0),
                );
                ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            }
            assert_eq!(
                feedback(&observe(&mut ui, &renderer, state.action_error_generation))
                    .2
                    .y,
                0.0
            );
            assert_visible(
                &observe(&mut ui, &renderer, state.action_error_generation),
                &error,
            );
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(format!("sync-error-up:{error}"))]
            );
            assert!(press_enter(&mut ui, &mut renderer).is_empty());
            apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(format!("sync-error-down:{error}"))]
            );
            let mut messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(
                messages.as_slice(),
                [Message::ScrollActionError(value, true, _)] if value == &error
            ));
            let cache = ui.into_cache();
            let task = update(&mut state, messages.remove(0));
            ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            let cache = ui.into_cache();
            let cache =
                settle_foreground_error(&mut state, cache, &mut renderer, Size::new(560.0, 480.0));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let raised = observe(&mut ui, &renderer, state.action_error_generation);
            assert_eq!(page_offsets(&raised), page_before_scroll);

            // Starting a fresh action does not clear the historical error.
            // Its newly accepted, identical failure must nevertheless reset.
            assert!(feedback(&raised).2.y > 0.0);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(original_id.clone()));
            let cache = ui.into_cache();
            let retry = if page == "detail-remove" {
                let reviewed = state.sets[0].clone();
                drop(update(&mut state, Message::Remove(reviewed)));
                update(&mut state, Message::Removed(Err(long.clone())))
            } else {
                drop(update(&mut state, Message::OpenFolder("folder".into())));
                update(
                    &mut state,
                    Message::FolderOpened("folder".into(), Err(long.clone())),
                )
            };
            assert_eq!(state.action_error.as_deref(), Some(error.as_str()));
            ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let retry_page =
                page_offsets(&observe(&mut ui, &renderer, state.action_error_generation));
            apply_focus_task(&mut ui, &renderer, retry);
            let cache = ui.into_cache();
            let cache =
                settle_foreground_error(&mut state, cache, &mut renderer, Size::new(560.0, 480.0));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let retried = observe(&mut ui, &renderer, state.action_error_generation);
            assert_eq!(feedback(&retried).2.y, 0.0);
            assert_eq!(page_offsets(&retried), retry_page);
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::from(original_id.clone())]
            );

            let stale_generation = state.action_error_generation;
            // A changed error resets only its own scroll. Stale controls cannot
            // scroll or dismiss it, and short messages reclaim their unused height.
            apply_focus_task(&mut ui, &renderer, keyboard::focus(original_id.clone()));
            let cache = ui.into_cache();
            let task = update(
                &mut state,
                Message::FolderOpened("new-folder".into(), Err("Short failure".into())),
            );
            let latest = state.action_error.clone().unwrap();
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            // A larger page viewport may naturally clamp its existing offset;
            // the reset operation itself must touch only the feedback scroll.
            let rebuilt_page =
                page_offsets(&observe(&mut ui, &renderer, state.action_error_generation));
            apply_focus_task(&mut ui, &renderer, task);
            let cache = ui.into_cache();
            let cache =
                settle_foreground_error(&mut state, cache, &mut renderer, Size::new(560.0, 480.0));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            let short = observe(&mut ui, &renderer, state.action_error_generation);
            assert_visible(&short, &latest);
            assert_eq!(feedback(&short).2.y, 0.0);
            assert!(feedback(&short).0.height < bounds.height);
            assert_eq!(page_offsets(&short), rebuilt_page);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(original_id)]);
            let cache = ui.into_cache();
            assert!(
                iced_runtime::task::into_stream(update(
                    &mut state,
                    Message::ScrollActionError(error.clone(), true, stale_generation)
                ))
                .is_none()
            );
            assert!(
                iced_runtime::task::into_stream(update(
                    &mut state,
                    Message::DismissActionError(error, stale_generation)
                ))
                .is_none()
            );
            assert_eq!(state.action_error.as_deref(), Some(latest.as_str()));
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus(format!("sync-dismiss-error:{latest}")),
            );
            let mut messages = press_enter(&mut ui, &mut renderer);
            let cache = ui.into_cache();
            let task = update(&mut state, messages.remove(0));
            assert!(state.action_error.is_none());
            let mut ui = TestUi::build(view(&state), Size::new(560.0, 480.0), cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-refresh")]);
        }
    }

    #[test]
    fn foreground_error_controls_accept_delayed_size_after_equal_sized_replacement() {
        let (mut state, initial) = boot();
        drop(initial);
        state.width = 560.0;
        drop(update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        ));
        let first = "First failure detail\n".repeat(12);
        let replacement = "Other failure detail\n".repeat(12);
        drop(set_action_error(&mut state, first.clone()));
        let mut renderer = focus_test_renderer();
        let size = Size::new(560.0, 480.0);
        let mut ui = TestUi::build(view(&state), size, Default::default(), &mut renderer);
        let mut pending = Vec::new();
        ui.update(
            &[iced::Event::Window(iced::window::Event::RedrawRequested(
                Instant::now(),
            ))],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut pending,
        );
        assert!(
            pending
                .iter()
                .any(|message| matches!(message, Message::ActionErrorContentResized(_)))
        );
        assert!(
            pending
                .iter()
                .any(|message| matches!(message, Message::ActionErrorViewportResized(_)))
        );
        let cache = ui.into_cache();
        // The retained Sensors have recorded their sizes, but the application
        // has not received them when another failure replaces the first.
        assert_eq!(state.action_error_scroll, ActionErrorScroll::default());
        let task = set_action_error(&mut state, replacement.clone());
        for message in pending {
            assert!(matches!(
                message,
                Message::ActionErrorContentResized(_)
                    | Message::ActionErrorViewportResized(_)
                    | Message::ActionErrorScrolled(_, _, _)
            ));
            assert_eq!(update(&mut state, message).units(), 0);
        }
        assert!(state.action_error_scroll.can_scroll(true));
        assert!(!state.action_error_scroll.can_scroll(false));
        let measured = (
            state.action_error_scroll.content_height,
            state.action_error_scroll.viewport_height,
        );
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, task);
        let cache = ui.into_cache();
        let cache = settle_foreground_error(&mut state, cache, &mut renderer, size);
        assert_eq!(
            (
                state.action_error_scroll.content_height,
                state.action_error_scroll.viewport_height
            ),
            measured
        );
        let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-error-down:{replacement}")),
        );
        assert!(matches!(
            press_enter(&mut ui, &mut renderer).as_slice(),
            [Message::ScrollActionError(error, true, _)] if error == &replacement
        ));
    }

    #[test]
    fn foreground_error_controls_follow_measured_overflow_and_reject_stale_actions() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};

        #[derive(Default)]
        struct Probe {
            feedback_id: Option<Id>,
            controls: Vec<Id>,
            control_bounds: Vec<(Id, Rectangle)>,
            paging_labels: Vec<(String, Rectangle)>,
            feedback: Option<(Rectangle, Rectangle, Vector)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push(id.clone());
                    self.control_bounds.push((id.clone(), bounds));
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                if matches!(value, "Scroll up" | "Scroll down") {
                    self.paging_labels.push((value.to_owned(), bounds));
                }
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                offset: Vector,
                _: &mut dyn Scrollable,
            ) {
                if id == self.feedback_id.as_ref() {
                    self.feedback = Some((bounds, content, offset));
                }
            }
        }
        fn probe(ui: &mut TestUi<'_>, renderer: &iced::Renderer, generation: u64) -> Probe {
            let mut probe = Probe {
                feedback_id: Some(action_error_scroll_id(generation).into()),
                ..Probe::default()
            };
            ui.operate(renderer, &mut probe);
            probe
        }
        fn dismiss_bounds(probe: &Probe, error: &str) -> Rectangle {
            probe
                .control_bounds
                .iter()
                .find(|(id, _)| id == &Id::from(format!("sync-dismiss-error:{error}")))
                .expect("Dismiss remains available")
                .1
        }
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            let size = Size::new(width, 480.0);
            let (mut state, initial) = boot();
            drop(initial);
            state.width = width;
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            drop(set_action_error(
                &mut state,
                "first-folder: Opener unavailable".into(),
            ));
            let error = state.action_error.clone().unwrap();
            let cache =
                settle_foreground_error(&mut state, Default::default(), &mut renderer, size);
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);
            let seen = probe(&mut ui, &renderer, state.action_error_generation);
            let (bounds, content, offset) = seen.feedback.unwrap();
            assert!(content.height <= bounds.height && offset.y == 0.0);
            assert!(seen.paging_labels.is_empty());
            assert!(
                !seen
                    .controls
                    .contains(&Id::from(format!("sync-error-up:{error}")))
            );
            assert!(
                !seen
                    .controls
                    .contains(&Id::from(format!("sync-error-down:{error}")))
            );
            let dismiss = Id::from(format!("sync-dismiss-error:{error}"));
            assert!(seen.controls.contains(&dismiss));
            apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-refresh"));
            let mut visited = Vec::new();
            for _ in 0..seen.controls.len() {
                apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                visited.extend(focused_ids(&mut ui, &renderer));
            }
            assert!(visited.contains(&dismiss));
            assert!(!visited.contains(&Id::from(format!("sync-error-up:{error}"))));
            assert!(!visited.contains(&Id::from(format!("sync-error-down:{error}"))));
        }

        let wide = Size::new(1180.0, 480.0);
        let narrow = Size::new(560.0, 480.0);
        for owner in ["up", "down", "dismiss", "unrelated"] {
            let (mut state, initial) = boot();
            drop(initial);
            state.width = narrow.width;
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            let error = "A readable failure sentence. ".repeat(18);
            drop(set_action_error(&mut state, error.clone()));
            let cache =
                settle_foreground_error(&mut state, Default::default(), &mut renderer, narrow);
            let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
            if owner == "up" {
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus(format!("sync-error-down:{error}")),
                );
                let mut messages = press_enter(&mut ui, &mut renderer);
                assert!(matches!(
                    messages.as_slice(),
                    [Message::ScrollActionError(value, true, _)] if value == &error
                ));
                let cache = ui.into_cache();
                let task = update(&mut state, messages.remove(0));
                ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                let cache = ui.into_cache();
                let cache = settle_foreground_error(&mut state, cache, &mut renderer, narrow);
                ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
            }
            let owner_id = Id::from(match owner {
                "up" => format!("sync-error-up:{error}"),
                "down" => format!("sync-error-down:{error}"),
                "dismiss" => format!("sync-dismiss-error:{error}"),
                _ => "sync-refresh".into(),
            });
            apply_focus_task(&mut ui, &renderer, keyboard::focus(owner_id.clone()));
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&owner_id),
            );
            let (bounds, content, _) = probe(&mut ui, &renderer, state.action_error_generation)
                .feedback
                .unwrap();
            assert!(content.height > bounds.height);
            let cache = ui.into_cache();
            let task = update(&mut state, Message::Resized(wide.width));
            ui = TestUi::build(view(&state), wide, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            // Width alone must not guess ownership or transfer focus before
            // the actual Sensors report that the text now fits.
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&owner_id),
            );
            let cache = ui.into_cache();
            let cache = settle_foreground_error(&mut state, cache, &mut renderer, wide);
            let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
            let seen = probe(&mut ui, &renderer, state.action_error_generation);
            let (bounds, content, _) = seen.feedback.unwrap();
            assert!(content.height <= bounds.height);
            assert!(seen.paging_labels.is_empty());
            let expected = if matches!(owner, "up" | "down") {
                Id::from(format!("sync-dismiss-error:{error}"))
            } else {
                owner_id
            };
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&expected),
            );
            // No hidden wrapper owns focus (and therefore no hidden focus ring),
            // remains a Tab stop, or can emit a paging action.
            for direction in ["up", "down"] {
                assert!(
                    !seen
                        .controls
                        .contains(&Id::from(format!("sync-error-{direction}:{error}")))
                );
            }
            let focused_bounds = seen
                .control_bounds
                .iter()
                .find(|(id, _)| id == &expected)
                .unwrap()
                .1;
            assert!(focused_bounds.width > 0.0 && focused_bounds.height > 0.0);
            let messages = press_enter(&mut ui, &mut renderer);
            if owner == "unrelated" {
                assert!(matches!(messages.as_slice(), [Message::Refresh]));
            } else {
                assert!(matches!(
                    messages.as_slice(),
                    [Message::DismissActionError(value, _)] if value == &error
                ));
            }
            for _ in 0..32 {
                apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                let focused = focused_ids(&mut ui, &renderer);
                assert!(!focused.contains(&Id::from(format!("sync-error-up:{error}"))));
                assert!(!focused.contains(&Id::from(format!("sync-error-down:{error}"))));
            }
            assert_eq!(state.action_error.as_deref(), Some(error.as_str()));
        }
        // A queued geometry task must resolve both identity and visibility from
        // the current tree, not its earlier Sensor callback's focus snapshot.
        for continuation in ["replacement", "identical-replacement", "restored-overflow"] {
            let (mut state, initial) = boot();
            drop(initial);
            state.width = narrow.width;
            drop(update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ));
            let error = "A readable failure sentence. ".repeat(18);
            drop(set_action_error(&mut state, error.clone()));
            let cache =
                settle_foreground_error(&mut state, Default::default(), &mut renderer, narrow);
            let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
            let down_id = Id::from(format!("sync-error-down:{error}"));
            apply_focus_task(&mut ui, &renderer, keyboard::focus(down_id.clone()));
            let cache = ui.into_cache();
            let task = update(&mut state, Message::Resized(wide.width));
            let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, task);
            let mut messages = Vec::new();
            ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(!messages.is_empty());
            let cache = ui.into_cache();
            let mut delayed = Vec::new();
            for message in messages {
                assert!(matches!(
                    message,
                    Message::ActionErrorContentResized(_)
                        | Message::ActionErrorViewportResized(_)
                        | Message::ActionErrorScrolled(_, _, _)
                ));
                let task = update(&mut state, message);
                if task.units() > 0 {
                    delayed.push(task);
                }
            }
            assert!(!state.action_error_scroll.can_scroll(false));
            assert!(!state.action_error_scroll.can_scroll(true));
            let (mut ui, expected, current_error) = if continuation == "identical-replacement" {
                let task = set_action_error(&mut state, error.clone());
                let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
                for old in delayed.drain(..) {
                    apply_focus_task(&mut ui, &renderer, old);
                }
                assert_eq!(focused_ids(&mut ui, &renderer), [down_id]);
                apply_focus_task(&mut ui, &renderer, task);
                (ui, Id::from(format!("sync-dismiss-error:{error}")), error)
            } else if continuation == "replacement" {
                let replacement = error.replacen('A', "B", 1);
                let task = set_action_error(&mut state, replacement.clone());
                let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                apply_focus_task(&mut ui, &renderer, keyboard::focus("sync-refresh"));
                (ui, Id::from("sync-refresh"), replacement)
            } else {
                let task = update(&mut state, Message::Resized(narrow.width));
                let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
                apply_focus_task(&mut ui, &renderer, task);
                let mut messages = Vec::new();
                ui.update(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                let cache = ui.into_cache();
                for message in messages {
                    assert!(matches!(
                        message,
                        Message::ActionErrorContentResized(_)
                            | Message::ActionErrorViewportResized(_)
                            | Message::ActionErrorScrolled(_, _, _)
                    ));
                    let task = update(&mut state, message);
                    if task.units() > 0 {
                        delayed.push(task);
                    }
                }
                assert!(state.action_error_scroll.can_scroll(true));
                (
                    TestUi::build(view(&state), narrow, cache, &mut renderer),
                    down_id,
                    error,
                )
            };
            for task in delayed {
                apply_focus_task(&mut ui, &renderer, task);
            }
            assert_eq!(
                focused_ids(&mut ui, &renderer).as_slice(),
                std::slice::from_ref(&expected),
            );
            assert_eq!(state.action_error.as_deref(), Some(current_error.as_str()));
            let seen = probe(&mut ui, &renderer, state.action_error_generation);
            if continuation != "restored-overflow" {
                assert!(seen.paging_labels.is_empty());
            } else {
                assert_eq!(seen.paging_labels.len(), 2);
                let (bounds, content, _) = seen.feedback.unwrap();
                assert!(content.height > bounds.height);
            }
        }
        let (mut state, initial) = boot();
        drop(initial);
        state.width = wide.width;
        drop(update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        ));
        let error = "A readable failure sentence. ".repeat(18);
        drop(set_action_error(&mut state, error.clone()));
        let cache = settle_foreground_error(&mut state, Default::default(), &mut renderer, wide);
        let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
        let seen = probe(&mut ui, &renderer, state.action_error_generation);
        let (bounds, content, _) = seen.feedback.unwrap();
        assert!(content.height <= bounds.height, "wide fixture must fit");
        assert!(seen.paging_labels.is_empty());
        let wide_feedback_width = bounds.width;
        let dismiss_before_resize = dismiss_bounds(&seen, &error);
        let dismiss_gap_before_resize = dismiss_before_resize.y - (bounds.y + bounds.height);
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-dismiss-error:{error}")),
        );
        assert!(!state.action_error_scroll.can_scroll(false));
        assert!(!state.action_error_scroll.can_scroll(true));
        let cache = ui.into_cache();
        state.width = narrow.width;
        let cache = settle_foreground_error(&mut state, cache, &mut renderer, narrow);
        let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
        let seen = probe(&mut ui, &renderer, state.action_error_generation);
        let (bounds, content, _) = seen.feedback.unwrap();
        assert!(
            content.height > bounds.height,
            "narrow wrapping must create overflow"
        );
        assert_eq!(
            wide_feedback_width - bounds.width,
            wide.width - narrow.width,
            "paging visibility must not consume any of the error text width",
        );
        assert_eq!(
            seen.paging_labels
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["Scroll up", "Scroll down"],
        );
        let dismiss_after_resize = dismiss_bounds(&seen, &error);
        assert_eq!(
            (
                dismiss_after_resize.x,
                dismiss_after_resize.width,
                dismiss_after_resize.height,
            ),
            (
                dismiss_before_resize.x,
                dismiss_before_resize.width,
                dismiss_before_resize.height,
            ),
        );
        assert!(
            ((dismiss_after_resize.y - (bounds.y + bounds.height)) - dismiss_gap_before_resize)
                .abs()
                < 0.01
        );
        assert!(dismiss_after_resize.y >= 0.0);
        assert!(dismiss_after_resize.y + dismiss_after_resize.height <= narrow.height + 0.5);
        assert_eq!(
            focused_ids(&mut ui, &renderer),
            [Id::from(format!("sync-dismiss-error:{error}"))],
        );
        for (_, label_bounds) in &seen.paging_labels {
            assert!(label_bounds.height > 0.0 && label_bounds.height <= 18.0);
            assert!(label_bounds.x >= bounds.x);
            assert!(label_bounds.x + label_bounds.width <= dismiss_after_resize.x - 8.0);
        }
        assert!(!state.action_error_scroll.can_scroll(false));
        assert!(state.action_error_scroll.can_scroll(true));
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-error-down:{error}")),
        );
        let mut messages = press_enter(&mut ui, &mut renderer);
        assert!(
            matches!(messages.as_slice(), [Message::ScrollActionError(value, true, _)] if value == &error)
        );
        let cache = ui.into_cache();
        let task = update(&mut state, messages.remove(0));
        let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, task);
        let cache = ui.into_cache();
        let cache = settle_foreground_error(&mut state, cache, &mut renderer, narrow);
        let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
        assert!(
            probe(&mut ui, &renderer, state.action_error_generation)
                .feedback
                .unwrap()
                .2
                .y
                > 0.0
        );
        let measured = (
            state.action_error_scroll.content_height,
            state.action_error_scroll.viewport_height,
        );
        let cache = ui.into_cache();
        // Identical dimensions produce no new Sensor event. Replacement must
        // retain them while the existing operation resets the actual scroll.
        let stale_generation = state.action_error_generation;
        let replacement = error.replacen('A', "B", 1);
        let task = set_action_error(&mut state, replacement.clone());
        assert_eq!(
            (
                state.action_error_scroll.content_height,
                state.action_error_scroll.viewport_height
            ),
            measured
        );
        let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, task);
        let cache = ui.into_cache();
        let cache = settle_foreground_error(&mut state, cache, &mut renderer, narrow);
        let mut ui = TestUi::build(view(&state), narrow, cache, &mut renderer);
        assert_eq!(
            probe(&mut ui, &renderer, state.action_error_generation)
                .feedback
                .unwrap()
                .2
                .y,
            0.0
        );
        assert!(state.action_error_scroll.can_scroll(true));
        apply_focus_task(
            &mut ui,
            &renderer,
            keyboard::focus(format!("sync-dismiss-error:{replacement}")),
        );
        let replacement_geometry = probe(&mut ui, &renderer, state.action_error_generation);
        let replacement_dismiss = dismiss_bounds(&replacement_geometry, &replacement);
        let replacement_feedback = replacement_geometry.feedback.unwrap().0;
        let replacement_gap =
            replacement_dismiss.y - (replacement_feedback.y + replacement_feedback.height);
        let cache = ui.into_cache();
        let expected = format!("{:?}", state.action_error_scroll);
        for stale in [
            Message::ActionErrorScrolled(error.clone(), 9999.0, stale_generation),
            Message::ScrollActionError(error.clone(), true, stale_generation),
            Message::DismissActionError(error, stale_generation),
        ] {
            assert_eq!(update(&mut state, stale).units(), 0);
            assert_eq!(format!("{:?}", state.action_error_scroll), expected);
            assert_eq!(state.action_error.as_deref(), Some(replacement.as_str()));
        }
        state.width = wide.width;
        let cache = settle_foreground_error(&mut state, cache, &mut renderer, wide);
        let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
        let seen = probe(&mut ui, &renderer, state.action_error_generation);
        let (bounds, content, _) = seen.feedback.unwrap();
        assert!(content.height <= bounds.height);
        assert!(seen.paging_labels.is_empty());
        let widened_dismiss = dismiss_bounds(&seen, &replacement);
        assert_eq!(
            (
                widened_dismiss.x,
                widened_dismiss.width,
                widened_dismiss.height,
            ),
            (
                replacement_dismiss.x,
                replacement_dismiss.width,
                replacement_dismiss.height,
            ),
        );
        assert!(((widened_dismiss.y - (bounds.y + bounds.height)) - replacement_gap).abs() < 0.01);
        assert!(widened_dismiss.y >= 0.0);
        assert!(widened_dismiss.y + widened_dismiss.height <= wide.height + 0.5);
        assert_eq!(
            focused_ids(&mut ui, &renderer),
            [Id::from(format!("sync-dismiss-error:{replacement}"))],
        );
        assert!(!state.action_error_scroll.can_scroll(false));
        assert!(!state.action_error_scroll.can_scroll(true));
        assert!(
            !seen
                .controls
                .contains(&Id::from(format!("sync-error-up:{replacement}")))
        );
        assert!(
            !seen
                .controls
                .contains(&Id::from(format!("sync-error-down:{replacement}")))
        );
        let cache = ui.into_cache();
        let generation = state.action_error_generation;
        let task = update(
            &mut state,
            Message::DismissActionError(replacement.clone(), generation),
        );
        let mut ui = TestUi::build(view(&state), wide, cache, &mut renderer);
        apply_focus_task(&mut ui, &renderer, task);
        assert!(
            probe(&mut ui, &renderer, state.action_error_generation)
                .feedback
                .is_none()
        );
        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-refresh")]);
        let cache = ui.into_cache();
        assert_eq!(
            update(
                &mut state,
                Message::ActionErrorScrolled(replacement, 48.0, generation)
            )
            .units(),
            0
        );
        assert_eq!(state.action_error_scroll, ActionErrorScroll::default());
        drop(cache);
    }

    mod add_cancel_viewport_regressions {
        use super::*;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Scrollable;
        use iced_runtime::user_interface::Cache;

        #[derive(Clone, Debug)]
        struct Pane {
            bounds: Rectangle,
            content: Rectangle,
            translation: Vector,
        }

        #[derive(Default)]
        struct Panes(Vec<Pane>);

        impl Operation for Panes {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                _: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.0.push(Pane {
                    bounds,
                    content,
                    translation,
                });
            }
        }

        fn panes(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> [Pane; 2] {
            let mut probe = Panes::default();
            ui.operate(renderer, &mut probe);
            probe
                .0
                .try_into()
                .expect("the browsing view has sidebar and detail panes")
        }

        fn fixture(width: f32) -> State {
            let (mut state, load) = boot();
            drop(load);
            state.width = width;
            state.busy = false;
            state.discovering = false;
            state.online = true;
            state.account_id = Some("account-a".into());
            state.sets = (0..8)
                .map(|index| {
                    saved_space(
                        &format!("space-{index}"),
                        &format!("Folder {index}"),
                        &format!("unopened-{index}"),
                    )
                })
                .collect();
            state.selected = Some("space-7".into());
            state.notice = Some("Retained detailed sync feedback.\n".repeat(40));
            state
        }

        fn build<'a>(
            state: &'a State,
            cache: Cache,
            renderer: &mut iced::Renderer,
            height: f32,
        ) -> TestUi<'a> {
            TestUi::build(view(state), Size::new(state.width, height), cache, renderer)
        }

        fn scroll(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer, detail: &str, pointer: bool) {
            if pointer {
                for index in 0..2 {
                    let viewport = panes(ui, renderer)[index].bounds;
                    let mut messages = Vec::new();
                    let (_, statuses) = ui.update(
                        &[iced::Event::Mouse(mouse::Event::WheelScrolled {
                            delta: mouse::ScrollDelta::Pixels {
                                x: 0.0,
                                y: if index == 0 { -10000.0 } else { -180.0 },
                            },
                        })],
                        mouse::Cursor::Available(iced::Point::new(
                            viewport.center_x(),
                            viewport.center_y(),
                        )),
                        renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert_eq!(statuses, [iced::event::Status::Captured]);
                    assert!(
                        messages.is_empty(),
                        "scrolling must not submit application actions"
                    );
                }
            } else {
                struct End;
                impl Operation for End {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn scrollable(
                        &mut self,
                        _: Option<&Id>,
                        bounds: Rectangle,
                        content: Rectangle,
                        _: Vector,
                        state: &mut dyn Scrollable,
                    ) {
                        state.scroll_to(scrollable::AbsoluteOffset {
                            x: None,
                            y: Some((content.height - bounds.height).max(0.0)),
                        });
                    }
                }
                let mut end = iced::advanced::widget::operation::scope("sync-sidebar".into(), End);
                ui.operate(renderer, &mut end);
                apply_focus_task(ui, renderer, keyboard::scroll_page(detail.to_owned(), true));
            }
        }

        fn open_add(state: &mut State, cache: Cache, renderer: &mut iced::Renderer) -> Cache {
            let task = update(state, Message::Add);
            assert!(state.creating);
            let mut ui = build(state, cache, renderer, 480.0);
            apply_focus_task(&mut ui, renderer, task);
            assert_eq!(focused_ids(&mut ui, renderer), [Id::from("sync-name")]);
            ui.into_cache()
        }

        fn cancel_chooser(state: &mut State, cache: Cache, renderer: &mut iced::Renderer) -> Cache {
            // Do not poll the native picker future. Its genuine cancellation
            // message drives the real reducer and disabled-widget transition.
            drop(update(state, Message::ChooseFolder));
            let cache = build(state, cache, renderer, 480.0).into_cache();
            let generation = state.form_generation;
            let task = update(state, Message::FolderChosen(generation, None));
            let mut ui = build(state, cache, renderer, 480.0);
            apply_focus_task(&mut ui, renderer, task);
            assert!(!state.busy && state.creating && state.form_operation.is_none());
            ui.into_cache()
        }

        fn escape(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer) -> Message {
            use iced::keyboard::{Key, Location, Modifiers, key};
            let event = iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key: Key::Named(key::Named::Escape),
                modified_key: Key::Named(key::Named::Escape),
                physical_key: key::Physical::Code(key::Code::Escape),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            });
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&event),
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty());
            let message = key_event(event, statuses[0], iced::window::Id::unique()).unwrap();
            assert!(matches!(message, Message::CancelAdd));
            message
        }

        fn assert_positions(before: &[Pane; 2], after: &[Pane; 2], context: &str) {
            for (index, (before, after)) in before.iter().zip(after).enumerate() {
                let expected = before
                    .translation
                    .y
                    .min((after.content.height - after.bounds.height).max(0.0));
                assert!(
                    (after.translation.y - expected).abs() <= 1.0,
                    "{context}: cancel must retain pane {index}'s reading position; expected {expected}, got {}; before={before:?}; after={after:?}",
                    after.translation.y,
                );
            }
        }

        #[test]
        fn cancel_returns_to_scrolled_folder_after_direct_or_chooser_detour() {
            let mut renderer = focus_test_renderer();
            for width in [640.0, 1180.0] {
                for chooser in [false, true] {
                    let mut state = fixture(width);
                    let original = (
                        state.account_id.clone(),
                        state.selected.clone(),
                        state.sets.clone(),
                    );
                    let detail = folder_detail_scroll_id(selected_set(&state).unwrap());
                    let mut ui = build(&state, Cache::default(), &mut renderer, 480.0);
                    apply_focus_task(
                        &mut ui,
                        &renderer,
                        keyboard::focus("centeralsync-control-1:"),
                    );
                    scroll(&mut ui, &mut renderer, &detail, chooser);
                    let before = panes(&mut ui, &renderer);
                    assert!(before.iter().all(|pane| pane.translation.y > 0.0));
                    // Enter activates the actual Add button. No redraw notification
                    // is inserted between scrolling and accepting this action.
                    let messages = press_enter(&mut ui, &mut renderer);
                    assert!(matches!(messages.as_slice(), [Message::Add]));
                    let cache = ui.into_cache();
                    let mut cache = open_add(&mut state, cache, &mut renderer);
                    if chooser {
                        cache = cancel_chooser(&mut state, cache, &mut renderer);
                        // Re-entering the already open form must keep the original bookmark.
                        cache = open_add(&mut state, cache, &mut renderer);
                    }
                    let mut ui = build(&state, cache, &mut renderer, 480.0);
                    let message = if chooser {
                        escape(&mut ui, &mut renderer)
                    } else {
                        Message::CancelAdd
                    };
                    let cache = ui.into_cache();
                    let task = update(&mut state, message);
                    let mut ui = build(&state, cache, &mut renderer, 480.0);
                    apply_focus_task(&mut ui, &renderer, task);
                    assert_positions(
                        &before,
                        &panes(&mut ui, &renderer),
                        &format!("{width}/{chooser}"),
                    );
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from("centeralsync-control-1:")]
                    );
                    assert_eq!(
                        (
                            state.account_id.clone(),
                            state.selected.clone(),
                            state.sets.clone()
                        ),
                        original
                    );
                    assert!(!state.creating && !state.busy && state.form_operation.is_none());
                }
            }
        }

        #[test]
        fn cancel_keeps_same_origin_through_discovery_but_drops_changed_origin() {
            let mut renderer = focus_test_renderer();
            for change in [
                "unrelated-row",
                "account",
                "folder",
                "selection",
                "non-cancel",
            ] {
                let mut state = fixture(640.0);
                let detail = folder_detail_scroll_id(selected_set(&state).unwrap());
                let mut ui = build(&state, Cache::default(), &mut renderer, 480.0);
                scroll(&mut ui, &mut renderer, &detail, false);
                let before = panes(&mut ui, &renderer);
                let cache = ui.into_cache();
                let cache = open_add(&mut state, cache, &mut renderer);
                let mut loaded = Loaded {
                    pending: Ok(Vec::new()),
                    account_id: state.account_id.clone(),
                    sets: state.sets.clone(),
                    groups: state.groups.clone(),
                    available: state.available.clone(),
                    online: state.online,
                    error: state.notice.clone(),
                };
                match change {
                    "unrelated-row" => {
                        loaded
                            .sets
                            .push(saved_space("later", "Later", "unopened-later"))
                    }
                    "account" => loaded.account_id = Some("account-b".into()),
                    "folder" => loaded.sets[7].local_root = "unopened-replacement".into(),
                    "selection" => {
                        loaded.sets.remove(7);
                    }
                    "non-cancel" => {}
                    _ => unreachable!(),
                }
                drop(update(&mut state, Message::Loaded(Ok(loaded))));
                let cache = build(&state, cache, &mut renderer, 480.0).into_cache();
                let task = if change == "non-cancel" {
                    update(&mut state, Message::Select("space-7".into()))
                } else {
                    update(&mut state, Message::CancelAdd)
                };
                let mut ui = build(&state, cache, &mut renderer, 480.0);
                if change != "non-cancel" {
                    apply_focus_task(&mut ui, &renderer, task);
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from("centeralsync-control-1:")]
                    );
                } else {
                    drop(task);
                }
                let after = panes(&mut ui, &renderer);
                if change == "unrelated-row" {
                    assert_positions(&before, &after, change);
                } else {
                    assert!(
                        after.iter().all(|pane| pane.translation.y == 0.0),
                        "{change}: stale origin must not receive a saved offset: {after:?}"
                    );
                }
            }
        }

        #[test]
        fn empty_cancel_return_cannot_scroll_a_later_discovery() {
            let mut renderer = focus_test_renderer();
            for settle_empty in [false, true] {
                let mut state = fixture(640.0);
                state.sets.clear();
                state.selected = None;
                state.notice = None;
                state.available = (0..8)
                    .map(|index| available_space("account-a", &format!("available-{index}")))
                    .collect();
                let available = state.available.clone();
                let mut ui = build(&state, Cache::default(), &mut renderer, 480.0);
                scroll(&mut ui, &mut renderer, "no-selected-detail", false);
                assert!(panes(&mut ui, &renderer)[0].translation.y > 0.0);
                let cache = ui.into_cache();
                let cache = open_add(&mut state, cache, &mut renderer);
                state.available.clear();
                let cache = build(&state, cache, &mut renderer, 480.0).into_cache();
                let mut task = Some(update(&mut state, Message::CancelAdd));
                let mut ui = build(&state, cache, &mut renderer, 480.0);
                if settle_empty {
                    apply_focus_task(&mut ui, &renderer, task.take().unwrap());
                }
                let cache = ui.into_cache();
                state.available = available;
                let mut ui = build(&state, cache, &mut renderer, 480.0);
                if let Some(task) = task {
                    apply_focus_task(&mut ui, &renderer, task);
                }
                assert_eq!(
                    panes(&mut ui, &renderer)[0].translation.y,
                    0.0,
                    "the absent return pane cannot donate an offset to later discovery"
                );
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    [Id::from("centeralsync-control-1:")]
                );
            }
        }

        #[test]
        fn return_layouts_and_fit_clamping_do_not_lose_or_resurrect_offsets() {
            let mut renderer = focus_test_renderer();
            let mut state = fixture(640.0);
            let detail = folder_detail_scroll_id(selected_set(&state).unwrap());
            let mut ui = build(&state, Cache::default(), &mut renderer, 480.0);
            scroll(&mut ui, &mut renderer, &detail, false);
            let before = panes(&mut ui, &renderer);
            let cache = ui.into_cache();
            let cache = open_add(&mut state, cache, &mut renderer);
            let task = update(&mut state, Message::CancelAdd);
            // A provisional return layout must not consume the frozen positions.
            let cache = build(&state, cache, &mut renderer, 2000.0).into_cache();
            let mut ui = build(&state, cache, &mut renderer, 480.0);
            apply_focus_task(&mut ui, &renderer, task);
            assert_positions(
                &before,
                &panes(&mut ui, &renderer),
                "repeated return layout",
            );
            let cache = ui.into_cache();

            // Fit both panes, then immediately open Add without a redraw. The
            // next return must remember actual zero, not a prior notification.
            let original_sets = state.sets.clone();
            let original_notice = state.notice.clone();
            state.sets.retain(|set| set.id == "space-7");
            state.notice = None;
            let mut ui = build(&state, cache, &mut renderer, 2000.0);
            let fit = panes(&mut ui, &renderer);
            assert!(
                fit.iter().all(|pane| pane.translation.y == 0.0),
                "fit fixture must actually clamp both panes: {fit:?}"
            );
            let cache = ui.into_cache();
            let cache = open_add(&mut state, cache, &mut renderer);
            state.sets = original_sets;
            state.notice = original_notice;
            let cache = build(&state, cache, &mut renderer, 480.0).into_cache();
            let task = update(&mut state, Message::CancelAdd);
            let mut ui = build(&state, cache, &mut renderer, 480.0);
            apply_focus_task(&mut ui, &renderer, task);
            assert!(
                panes(&mut ui, &renderer)
                    .iter()
                    .all(|pane| pane.translation.y == 0.0)
            );
            // Now capture positive offsets and shrink while Add is open. This
            // proves restoration stores a clamped value, rather than leaving
            // an oversized latent offset hidden by the fitted return layout.
            scroll(&mut ui, &mut renderer, &detail, false);
            assert!(
                panes(&mut ui, &renderer)
                    .iter()
                    .all(|pane| pane.translation.y > 0.0)
            );
            let cache = ui.into_cache();
            let grown_sets = state.sets.clone();
            let grown_notice = state.notice.clone();
            let cache = open_add(&mut state, cache, &mut renderer);
            state.sets.retain(|set| set.id == "space-7");
            state.notice = None;
            let cache = build(&state, cache, &mut renderer, 2000.0).into_cache();
            let task = update(&mut state, Message::CancelAdd);
            let mut ui = build(&state, cache, &mut renderer, 2000.0);
            apply_focus_task(&mut ui, &renderer, task);
            assert!(
                panes(&mut ui, &renderer)
                    .iter()
                    .all(|pane| pane.translation.y == 0.0)
            );
            let cache = ui.into_cache();
            state.sets = grown_sets;
            state.notice = grown_notice;
            let mut ui = build(&state, cache, &mut renderer, 480.0);
            assert!(
                panes(&mut ui, &renderer)
                    .iter()
                    .all(|pane| pane.translation.y == 0.0),
                "growing content after the settled return must not resurrect a saved offset"
            );
        }
    }

    #[test]
    fn cancel_returns_focus_to_an_enabled_origin_after_view_rebuild() {
        use iced::advanced::widget::Id;
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for origin in ["create", "attach", "review"] {
                for pending in ["idle", "background", "refresh"] {
                    if origin == "review" && pending == "background" {
                        continue; // Tick intentionally leaves account reviews alone.
                    }
                    let (mut state, _) = boot();
                    state.width = width;
                    state.busy = false;
                    state.account_id = Some("account-a".into());
                    let mut set = saved_space("saved", "Saved", "saved-folder");
                    if origin == "review" {
                        set.account_id = None;
                    }
                    state.sets = vec![set.clone()];
                    state.selected = Some(set.id.clone());
                    let available = available_space("account-a", "shared");
                    state.available = vec![available.clone()];
                    let cache = test_ui(&state, Default::default(), &mut renderer).into_cache();
                    let start = match origin {
                        "create" => update(&mut state, Message::Add),
                        "attach" => {
                            // Drop the picker future; drive its real cancellation result.
                            drop(update(&mut state, Message::Attach(available)));
                            drop(update(&mut state, Message::ChooseFolder));
                            let generation = state.form_generation;
                            update(&mut state, Message::FolderChosen(generation, None))
                        }
                        _ => update(
                            &mut state,
                            Message::ReviewAccount(AccountConfirmation {
                                set: set.clone(),
                                account_id: "account-a".into(),
                            }),
                        ),
                    };
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    apply_focus_task(&mut ui, &renderer, start);
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from(if origin == "review" {
                            "sync-account-cancel"
                        } else {
                            "sync-name"
                        })]
                    );
                    let cache = ui.into_cache();
                    match pending {
                        "background" => drop(update(&mut state, Message::Tick)),
                        "refresh" => drop(update(&mut state, Message::Refresh)),
                        _ => {}
                    }
                    let cache = test_ui(&state, cache, &mut renderer).into_cache();
                    let task = update(&mut state, Message::CancelAdd);
                    assert!(!state.creating && state.account_review.is_none());
                    assert_eq!(state.busy, pending != "idle");
                    assert_eq!(state.syncing, pending == "background");
                    let expected = if pending == "refresh" {
                        open_folder_control_id(&set)
                    } else if pending == "background" || origin == "create" {
                        "centeralsync-control-1:".into()
                    } else if origin == "attach" {
                        "centeralsync-control-3:account-a:shared".into()
                    } else {
                        "sync-review-account:saved:account-a".into()
                    };
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    apply_focus_task(&mut ui, &renderer, task);
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from(expected)],
                        "{origin}/{pending}/{width}"
                    );
                    let messages = press_enter(&mut ui, &mut renderer);
                    assert_eq!(messages.len(), 1, "{origin}/{pending}/{width}");
                    match &messages[0] {
                        Message::OpenFolder(path) => {
                            assert!(pending == "refresh" && *path == set.local_root)
                        }
                        Message::Add => assert!(pending == "background" || origin == "create"),
                        Message::Attach(row) => assert!(
                            origin == "attach"
                                && pending == "idle"
                                && row.account_id == "account-a"
                                && row.id == "shared"
                        ),
                        Message::ReviewAccount(review) => assert!(
                            origin == "review"
                                && pending == "idle"
                                && review.set == set
                                && review.account_id == "account-a"
                        ),
                        other => panic!("unexpected Cancel return action: {other:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn ordinary_tab_keeps_remove_target_name_and_full_path_visible() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct Probe {
            pending: Option<(Rectangle, Vector)>,
            ancestors: Vec<(Rectangle, Vector)>,
            focused: Option<(Id, Rectangle, bool)>,
            texts: Vec<(String, Rectangle, bool)>,
        }
        impl Probe {
            fn visible_bounds(&self, mut bounds: Rectangle) -> (Rectangle, bool) {
                let mut visible = true;
                for (viewport, translation) in self.ancestors.iter().rev() {
                    bounds.x -= translation.x;
                    bounds.y -= translation.y;
                    visible &= bounds.x >= viewport.x - 0.5
                        && bounds.y >= viewport.y - 0.5
                        && bounds.x + bounds.width <= viewport.x + viewport.width + 0.5
                        && bounds.y + bounds.height <= viewport.y + viewport.height + 0.5;
                }
                (bounds, visible)
            }
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let frame = self.pending.take();
                if let Some(frame) = frame {
                    self.ancestors.push(frame);
                }
                visit(self);
                if frame.is_some() {
                    self.ancestors.pop();
                }
            }
            fn scrollable(
                &mut self,
                _: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending = Some((bounds, translation));
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if state.is_focused() {
                    let (bounds, visible) = self.visible_bounds(bounds);
                    self.focused = Some((id.unwrap().clone(), bounds, visible));
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                let (bounds, visible) = self.visible_bounds(bounds);
                self.texts.push((text.into(), bounds, visible));
            }
        }
        fn inspect(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> Probe {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            probe
        }
        fn contains(outer: Rectangle, inner: Rectangle) -> bool {
            inner.x >= outer.x - 0.5
                && inner.y >= outer.y - 0.5
                && inner.x + inner.width <= outer.x + outer.width + 0.5
                && inner.y + inner.height <= outer.y + outer.height + 0.5
        }

        let tab = iced::Event::Keyboard(keys::Event::KeyPressed {
            key: keys::Key::Named(key::Named::Tab),
            modified_key: keys::Key::Named(key::Named::Tab),
            physical_key: key::Physical::Code(key::Code::Tab),
            location: keys::Location::Standard,
            modifiers: keys::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut renderer = focus_test_renderer();
        for width in [520.0, 560.0, 1180.0] {
            let (mut state, _) = boot();
            state.width = width;
            let selected = saved_space(
                "target-a",
                "Shared folder Ω",
                "owned-test/alpha/shared-folder",
            );
            let other = saved_space(
                "target-b",
                "Shared folder Ω",
                "owned-test/bravo/shared-folder",
            );
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets = vec![selected.clone(), other.clone()];
            drop(update(&mut state, Message::Loaded(Ok(loaded))));
            assert_eq!(state.selected.as_deref(), Some(selected.id.as_str()));
            let remove_id = Id::from(remove_control_id(&selected));
            let mut ui = TestUi::build(
                view(&state),
                Size::new(width, 480.0),
                Default::default(),
                &mut renderer,
            );
            // Use ordinary Tab from the initial unfocused UI, visiting both sidebar
            // rows without selecting either. Do not seed focus or scroll manually.
            let mut visited_other = false;
            let mut reached_remove = false;
            for _ in 0..16 {
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    std::slice::from_ref(&tab),
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(messages.is_empty());
                assert_eq!(statuses, [iced::event::Status::Captured]);
                let probe = inspect(&mut ui, &renderer);
                let (id, bounds, visible) = probe.focused.expect("Tab focuses a live control");
                visited_other |= id == Id::from(format!("centeralsync-control-2:{}", other.id));
                if id != remove_id {
                    continue;
                }
                reached_remove = true;
                assert!(visited_other, "Tab must pass the nonselected sidebar row");
                assert!(
                    visible,
                    "the complete contextual action must be visible at {width}"
                );
                for expected in [
                    format!("Remove “{}” from this device", selected.name),
                    selected.local_root.display().to_string(),
                ] {
                    assert!(
                        probe.texts.iter().any(|(text, text_bounds, visible)| {
                            text == &expected && *visible && contains(bounds, *text_bounds)
                        }),
                        "focused Remove must show its actual target inside its reveal bounds: {expected} at {width}"
                    );
                }
                assert!(
                    !probe.texts.iter().any(|(text, text_bounds, _)| {
                        text == &other.local_root.display().to_string()
                            && contains(bounds, *text_bounds)
                    }),
                    "the other sidebar folder must not label the selected action"
                );
                break;
            }
            assert!(reached_remove, "ordinary Tab must reach Remove at {width}");
            assert!(matches!(
                press_enter(&mut ui, &mut renderer).as_slice(),
                [Message::Remove(reviewed)] if reviewed == &selected
            ));
            drop(ui);
            assert_eq!(state.selected.as_deref(), Some(selected.id.as_str()));
            assert!(
                !state.busy,
                "do not run actual removal work in this UI regression"
            );
        }
    }

    #[test]
    fn refresh_and_failed_removal_keep_retry_focus_through_busy_rebuild() {
        use iced::advanced::widget::Id;
        use iced::keyboard::{self as keys, key};

        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for operation in ["refresh-ok", "refresh-error", "remove-error"] {
                for departure in ["stay", "tab", "pointer"] {
                    let (mut state, _) = boot();
                    state.width = width;
                    let target = saved_space("target", "Target", "target-folder");
                    let mut loaded = existing_space_outcome().loaded;
                    loaded.sets = vec![
                        target.clone(),
                        saved_space("other", "Other", "other-folder"),
                    ];
                    drop(update(&mut state, Message::Loaded(Ok(loaded.clone()))));
                    assert!(!state.discovering);
                    let remove = operation == "remove-error";
                    let id = if remove {
                        remove_control_id(&target)
                    } else {
                        "sync-refresh".into()
                    };
                    let mut ui = test_ui(&state, Default::default(), &mut renderer);
                    apply_focus_task(&mut ui, &renderer, keyboard::focus(id.clone()));
                    let messages = press_enter(&mut ui, &mut renderer);
                    if remove {
                        assert!(
                            matches!(messages.as_slice(), [Message::Remove(reviewed)] if reviewed == &target)
                        );
                    } else {
                        assert!(matches!(messages.as_slice(), [Message::Refresh]));
                    }
                    let cache = ui.into_cache();
                    // Construct the actual operation task without polling external work.
                    drop(update(&mut state, messages.into_iter().next().unwrap()));
                    assert!(state.busy && !state.syncing);
                    assert_eq!(state.discovering, !remove);
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
                    assert!(press_enter(&mut ui, &mut renderer).is_empty());
                    let cache = ui.into_cache();

                    let navigation = if departure == "tab" {
                        let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                            key: keys::Key::Named(key::Named::Tab),
                            modified_key: keys::Key::Named(key::Named::Tab),
                            physical_key: key::Physical::Code(key::Code::Tab),
                            location: keys::Location::Standard,
                            modifiers: keys::Modifiers::empty(),
                            text: None,
                            repeat: false,
                        });
                        let message = key_event(
                            event,
                            iced::event::Status::Ignored,
                            iced::window::Id::unique(),
                        )
                        .unwrap();
                        assert!(matches!(message, Message::MoveFocus(false)));
                        Some(update(&mut state, message))
                    } else {
                        None
                    };
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    if let Some(task) = navigation {
                        apply_focus_task(&mut ui, &renderer, task);
                    }
                    if departure == "pointer" {
                        let mut messages = Vec::new();
                        let _ = ui.update(
                            &[iced::Event::Mouse(mouse::Event::ButtonPressed(
                                mouse::Button::Left,
                            ))],
                            mouse::Cursor::Available(iced::Point::new(1.0, 1.0)),
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut messages,
                        );
                        assert!(messages.is_empty());
                    }
                    let expected_focus = focused_ids(&mut ui, &renderer);
                    if departure == "stay" {
                        assert_eq!(expected_focus, [Id::from(id.clone())]);
                    } else {
                        assert!(!expected_focus.contains(&Id::from(id.clone())));
                        if departure == "tab" {
                            assert!(!expected_focus.is_empty());
                        } else {
                            assert!(expected_focus.is_empty());
                        }
                    }
                    let cache = ui.into_cache();
                    let completion = match operation {
                        "refresh-ok" => {
                            // Refresh remains the same global action after account turnover.
                            loaded.account_id = Some("account-b".into());
                            update(&mut state, Message::Loaded(Ok(loaded)))
                        }
                        "refresh-error" => update(
                            &mut state,
                            Message::Loaded(Err("Local configuration could not be read".into())),
                        ),
                        _ => update(
                            &mut state,
                            Message::Removed(Err("Local configuration could not be saved".into())),
                        ),
                    };
                    assert!(!state.busy && state.pending_control.is_none());
                    assert!(!state.discovering);
                    assert_eq!(state.selected.as_deref(), Some(target.id.as_str()));
                    let mut ui = test_ui(&state, cache, &mut renderer);
                    if completion.units() > 0 {
                        // Remove failure scrolls its feedback; it must not focus anything.
                        apply_focus_task(&mut ui, &renderer, completion);
                    } else {
                        drop(completion);
                    }
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        expected_focus,
                        "{operation}/{departure}/{width}"
                    );
                    if operation == "refresh-error" {
                        // A successful reload removes the pending-error banner.
                        // Preserve whichever control (or no control) the user
                        // retained, without refocusing the original retry action.
                        let cache = ui.into_cache();
                        let mut recovered = existing_space_outcome().loaded;
                        recovered.sets = state.sets.clone();
                        recovered.account_id = state.account_id.clone();
                        drop(update(&mut state, Message::Loaded(Ok(recovered))));
                        ui = test_ui(&state, cache, &mut renderer);
                        assert_eq!(
                            focused_ids(&mut ui, &renderer),
                            expected_focus,
                            "recovered/{departure}/{width}"
                        );
                    }
                    let messages = press_enter(&mut ui, &mut renderer);
                    if departure == "stay" {
                        if remove {
                            assert!(
                                matches!(messages.as_slice(), [Message::Remove(reviewed)] if reviewed == &target)
                            );
                        } else {
                            assert!(matches!(messages.as_slice(), [Message::Refresh]));
                        }
                        drop(ui);
                        drop(update(&mut state, messages.into_iter().next().unwrap()));
                        assert!(state.busy && state.pending_control.is_some());
                    } else {
                        assert!(!messages.iter().any(|message| {
                            matches!(message, Message::Remove(_) | Message::Refresh)
                        }));
                    }
                }
            }
        }
    }

    #[test]
    fn pending_removal_focus_cannot_follow_a_changed_folder_or_view() {
        use iced::advanced::widget::Id;

        let mut renderer = focus_test_renderer();
        for change in [
            "selection",
            "root",
            "account",
            "removed",
            "draft",
            "review",
            "completion-account",
            "completion-root",
        ] {
            let (mut state, _) = boot();
            let target = saved_space("target", "Target", "target-folder");
            let other = saved_space("other", "Other", "other-folder");
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets = vec![target.clone(), other.clone()];
            drop(update(&mut state, Message::Loaded(Ok(loaded.clone()))));
            let id = remove_control_id(&target);
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(id.clone()));
            let cache = ui.into_cache();
            drop(update(&mut state, Message::Remove(target.clone())));
            let mut ui = test_ui(&state, cache, &mut renderer);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
            let mut cache = ui.into_cache();
            match change {
                "selection" => drop(update(&mut state, Message::Select(other.id.clone()))),
                "root" => state.sets[0].local_root = "replacement-folder".into(),
                "account" => state.sets[0].account_id = Some("account-b".into()),
                "removed" => {
                    state.sets.remove(0);
                }
                "draft" => {
                    state.creating = true;
                    state.draft_name = "Retained draft".into();
                }
                "review" => {
                    let mut unconfirmed = target.clone();
                    unconfirmed.account_id = None;
                    state.account_review = Some(AccountConfirmation {
                        set: unconfirmed,
                        account_id: "account-a".into(),
                    });
                }
                "completion-account" | "completion-root" => {}
                _ => unreachable!(),
            }
            if !change.starts_with("completion-") {
                let mut ui = test_ui(&state, cache, &mut renderer);
                assert!(!focused_ids(&mut ui, &renderer).contains(&Id::from(id.clone())));
                assert!(
                    !press_enter(&mut ui, &mut renderer)
                        .iter()
                        .any(|message| matches!(message, Message::Remove(_)))
                );
                cache = ui.into_cache();
            }
            let completion = if change.starts_with("completion-") {
                // No intermediate disabled rebuild: identity must also change on
                // the first enabled frame after an authoritative replacement.
                if change == "completion-account" {
                    loaded.sets[0].account_id = Some("account-b".into());
                } else {
                    loaded.sets[0].local_root = "replacement-folder".into();
                }
                update(&mut state, Message::Removed(Ok(loaded)))
            } else {
                update(
                    &mut state,
                    Message::Removed(Err("Removal did not complete".into())),
                )
            };
            assert!(!state.busy && state.pending_control.is_none());
            let mut ui = test_ui(&state, cache, &mut renderer);
            if change.starts_with("completion-") {
                // Check semantic identity before the existing success task can
                // move focus to Open folder and hide a retained stale control.
                assert!(
                    !focused_ids(&mut ui, &renderer).contains(&Id::from(id.clone())),
                    "{change}"
                );
                assert!(
                    !press_enter(&mut ui, &mut renderer)
                        .iter()
                        .any(|message| matches!(message, Message::Remove(_))),
                    "{change}"
                );
            }
            if completion.units() > 0 {
                apply_focus_task(&mut ui, &renderer, completion);
            } else {
                drop(completion);
            }
            assert!(
                !focused_ids(&mut ui, &renderer).contains(&Id::from(id)),
                "{change}"
            );
            assert!(
                !press_enter(&mut ui, &mut renderer)
                    .iter()
                    .any(|message| matches!(message, Message::Remove(_))),
                "{change}"
            );
            if change == "draft" {
                assert_eq!(state.draft_name, "Retained draft");
            }
        }
    }

    #[test]
    fn successful_completions_restore_focus_without_stealing_a_surviving_selection() {
        use iced::advanced::widget::Id;
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for kind in [
                "create",
                "attach",
                "confirm",
                "remove-last",
                "remove-next",
                "remove-survivor",
                "remove-replaced",
            ] {
                let (mut state, _) = boot();
                state.width = width;
                state.busy = false;
                state.account_id = Some("account-a".into());
                let existing = saved_space("existing", "Existing", "folder");
                let survivor = saved_space("survivor", "Survivor", "survivor-folder");
                state.sets = vec![existing.clone()];
                state.selected = Some(existing.id.clone());
                let mut cache = test_ui(&state, Default::default(), &mut renderer).into_cache();
                let expected;
                let task;
                match kind {
                    "create" | "attach" => {
                        let start = if kind == "attach" {
                            let available = available_space("account-a", "shared");
                            state.available = vec![available.clone()];
                            drop(update(&mut state, Message::Attach(available)));
                            drop(update(&mut state, Message::ChooseFolder));
                            let generation = state.form_generation;
                            update(&mut state, Message::FolderChosen(generation, None))
                        } else {
                            update(&mut state, Message::Add)
                        };
                        let mut ui = test_ui(&state, cache, &mut renderer);
                        apply_focus_task(&mut ui, &renderer, start);
                        assert_eq!(focused_ids(&mut ui, &renderer), [Id::from("sync-name")]);
                        cache = ui.into_cache();
                        drop(update(&mut state, Message::ChooseFolder));
                        let generation = state.form_generation;
                        drop(update(
                            &mut state,
                            Message::FolderChosen(generation, Some("new-folder".into())),
                        ));
                        cache = test_ui(&state, cache, &mut renderer).into_cache();
                        let mut outcome = existing_space_outcome();
                        outcome
                            .loaded
                            .sets
                            .push(saved_space("newly-saved", "New", "new-folder"));
                        if kind == "attach" {
                            outcome.error = Some("saved, but first sync failed".into());
                        }
                        let stale = update(
                            &mut state,
                            Message::Configured(generation.wrapping_sub(1), Ok(outcome.clone())),
                        );
                        assert!(iced_runtime::task::into_stream(stale).is_none());
                        assert!(state.creating && state.busy);
                        assert_eq!(
                            state.form_operation,
                            Some(FormOperation::Saving(generation))
                        );
                        cache = test_ui(&state, cache, &mut renderer).into_cache();
                        task = update(&mut state, Message::Configured(generation, Ok(outcome)));
                        assert!(!state.creating && state.form_operation.is_none());
                        if kind == "attach" {
                            assert!(
                                state
                                    .notice
                                    .as_deref()
                                    .unwrap()
                                    .contains("first sync failed")
                            );
                        }
                        // Saving retains the actual selected folder even when
                        // another row was created; there is no saved-ID payload.
                        expected = Some(existing.clone());
                    }
                    "confirm" => {
                        state.sets[0].account_id = None;
                        let review = AccountConfirmation {
                            set: state.sets[0].clone(),
                            account_id: "account-a".into(),
                        };
                        drop(update(&mut state, Message::ReviewAccount(review.clone())));
                        let mut ui = test_ui(&state, cache, &mut renderer);
                        apply_focus_task(
                            &mut ui,
                            &renderer,
                            keyboard::focus(confirmation_control_id(&review)),
                        );
                        cache = ui.into_cache();
                        drop(update(&mut state, Message::ConfirmAccount(review)));
                        let generation = state.confirming_account.unwrap();
                        cache = test_ui(&state, cache, &mut renderer).into_cache();
                        let loaded = existing_space_outcome().loaded;
                        let stale = update(
                            &mut state,
                            Message::AccountConfirmed(
                                generation.wrapping_sub(1),
                                Ok(loaded.clone()),
                            ),
                        );
                        assert!(iced_runtime::task::into_stream(stale).is_none());
                        assert!(state.busy && state.account_review.is_some());
                        assert_eq!(state.confirming_account, Some(generation));
                        assert!(state.sets[0].account_id.is_none());
                        cache = test_ui(&state, cache, &mut renderer).into_cache();
                        task = update(
                            &mut state,
                            Message::AccountConfirmed(generation, Ok(loaded)),
                        );
                        assert!(
                            state.account_review.is_none() && state.confirming_account.is_none()
                        );
                        expected = Some(existing.clone());
                    }
                    _ => {
                        if matches!(kind, "remove-next" | "remove-survivor") {
                            state.sets.push(survivor.clone());
                        }
                        let mut ui = test_ui(&state, cache, &mut renderer);
                        apply_focus_task(
                            &mut ui,
                            &renderer,
                            keyboard::focus(remove_control_id(&existing)),
                        );
                        cache = ui.into_cache();
                        drop(update(&mut state, Message::Remove(existing.clone())));
                        cache = test_ui(&state, cache, &mut renderer).into_cache();
                        if kind == "remove-survivor" {
                            drop(update(&mut state, Message::Select(survivor.id.clone())));
                            let mut ui = test_ui(&state, cache, &mut renderer);
                            apply_focus_task(
                                &mut ui,
                                &renderer,
                                keyboard::focus("centeralsync-control-2:survivor"),
                            );
                            cache = ui.into_cache();
                        }
                        let mut loaded = existing_space_outcome().loaded;
                        expected = match kind {
                            "remove-last" => None,
                            "remove-replaced" => {
                                let mut replacement = existing.clone();
                                replacement.local_root = "replacement-folder".into();
                                Some(replacement)
                            }
                            _ => Some(survivor.clone()),
                        };
                        loaded.sets = expected.iter().cloned().collect();
                        task = update(&mut state, Message::Removed(Ok(loaded)));
                    }
                }
                assert!(!state.busy);
                assert_eq!(
                    state.selected.as_deref(),
                    expected.as_ref().map(|set| set.id.as_str()),
                    "{kind}/{width}"
                );
                let mut ui = test_ui(&state, cache, &mut renderer);
                if kind == "remove-survivor" {
                    // An unrelated completion must not move the user's focus
                    // from a surviving sidebar selection to a detail button.
                    apply_focus_task(&mut ui, &renderer, task);
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from("centeralsync-control-2:survivor")]
                    );
                    assert!(
                        matches!(press_enter(&mut ui, &mut renderer).as_slice(), [Message::Select(id)] if id == "survivor")
                    );
                } else {
                    apply_focus_task(&mut ui, &renderer, task);
                    let target = expected
                        .as_ref()
                        .map(open_folder_control_id)
                        .unwrap_or_else(|| "centeralsync-control-1:".into());
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from(target)],
                        "{kind}/{width}"
                    );
                    let messages = press_enter(&mut ui, &mut renderer);
                    match expected {
                        Some(set) => assert!(
                            matches!(messages.as_slice(), [Message::OpenFolder(path)] if *path == set.local_root),
                            "{kind}/{width}: {messages:?}"
                        ),
                        None => assert!(
                            matches!(messages.as_slice(), [Message::Add]),
                            "{kind}/{width}: {messages:?}"
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn sidebar_focus_tracks_semantic_rows_through_discovery_changes() {
        use iced::advanced::widget::Id;
        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for change in [
                "insert",
                "remove",
                "account",
                "duplicate",
                "deduplicate",
                "saved-insert",
            ] {
                let (mut state, _) = boot();
                state.width = width;
                state.busy = false;
                state.account_id = Some("account-a".into());
                let mut saved = saved_space("saved", "Saved", "saved-folder");
                saved.enabled = false; // The real Tick follows the discovery path.
                state.sets = vec![saved.clone()];
                state.selected = Some(saved.id.clone());
                state.available = vec![
                    available_space("account-a", "m"),
                    available_space("account-a", "z"),
                ];
                if change == "deduplicate" {
                    state.available.push(available_space("account-a", "z"));
                }
                let mut ui = test_ui(&state, Default::default(), &mut renderer);
                apply_focus_task(
                    &mut ui,
                    &renderer,
                    keyboard::focus("centeralsync-control-3:account-a:z"),
                );
                assert_eq!(
                    focused_ids(&mut ui, &renderer),
                    [Id::from("centeralsync-control-3:account-a:z")]
                );
                let cache = ui.into_cache();
                drop(update(&mut state, Message::Tick));
                assert!(state.busy && state.syncing);
                let mut ui = test_ui(&state, cache, &mut renderer);
                if change != "deduplicate" {
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from("centeralsync-control-3:account-a:z")]
                    );
                }
                assert!(press_enter(&mut ui, &mut renderer).is_empty());
                let cache = ui.into_cache();
                let mut loaded = Loaded {
                    pending: Ok(Vec::new()),
                    account_id: Some("account-a".into()),
                    sets: vec![saved],
                    groups: vec![],
                    available: vec![
                        available_space("account-a", "m"),
                        available_space("account-a", "z"),
                    ],
                    online: true,
                    error: None,
                };
                match change {
                    "insert" => loaded
                        .available
                        .insert(0, available_space("account-a", "a")),
                    "remove" => {
                        loaded.available.pop();
                    }
                    "account" => {
                        loaded.account_id = Some("account-b".into());
                        loaded.available = vec![
                            available_space("account-b", "m"),
                            available_space("account-b", "z"),
                        ];
                    }
                    "duplicate" => loaded.available.push(available_space("account-a", "z")),
                    "saved-insert" => loaded
                        .sets
                        .insert(0, saved_space("earlier", "Earlier", "earlier-folder")),
                    _ => {}
                }
                drop(complete_background_discovery(
                    &mut state,
                    Ok(loaded),
                    Instant::now(),
                ));
                assert!(!state.busy && !state.syncing);
                let mut ui = test_ui(&state, cache, &mut renderer);
                let messages = press_enter(&mut ui, &mut renderer);
                if matches!(change, "insert" | "saved-insert") {
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from("centeralsync-control-3:account-a:z")]
                    );
                    assert!(
                        matches!(messages.as_slice(), [Message::Attach(row)] if row.account_id == "account-a" && row.id == "z"),
                        "{change}/{width}: {messages:?}"
                    );
                } else {
                    assert!(
                        focused_ids(&mut ui, &renderer).is_empty(),
                        "{change}/{width}"
                    );
                    assert!(messages.is_empty(), "{change}/{width}: {messages:?}");
                }
            }
        }
    }

    #[test]
    fn discovery_reveals_retained_sidebar_focus_without_moving_other_focus() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Scrollable};

        // Observe actual laid-out bounds and scrolling, without choosing focus
        // or duplicating the production reveal target/offset calculation.
        #[derive(Default)]
        struct VisibilityProbe {
            pending: Option<(Rectangle, Vector)>,
            ancestors: Vec<(Rectangle, Vector)>,
            focused: Vec<(Id, bool)>,
            translations: Vec<Vector>,
        }
        impl Operation for VisibilityProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let frame = self.pending.take();
                if let Some(frame) = frame {
                    self.ancestors.push(frame);
                }
                visit(self);
                if frame.is_some() {
                    self.ancestors.pop();
                }
            }
            fn scrollable(
                &mut self,
                _: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending = Some((bounds, translation));
                self.translations.push(translation);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                mut bounds: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if !state.is_focused() {
                    return;
                }
                let Some(id) = id else { return };
                let mut visible = true;
                for (viewport, translation) in self.ancestors.iter().rev() {
                    bounds.x -= translation.x;
                    bounds.y -= translation.y;
                    visible &= bounds.y >= viewport.y - 0.5
                        && bounds.y + bounds.height <= viewport.y + viewport.height + 0.5;
                }
                self.focused.push((id.clone(), visible));
            }
        }
        fn observe(ui: &mut TestUi<'_>, renderer: &iced::Renderer) -> VisibilityProbe {
            let mut probe = VisibilityProbe::default();
            ui.operate(renderer, &mut probe);
            probe
        }

        let mut renderer = focus_test_renderer();
        for width in [560.0, 1180.0] {
            for change in [
                "insert",
                "saved-insert",
                "remove",
                "account",
                "detail",
                "none",
                "unchanged",
                "moved-to-detail",
            ] {
                let (mut state, _) = boot();
                state.width = width;
                state.busy = false;
                state.account_id = Some("account-a".into());
                let mut saved = saved_space("saved", "Saved", "saved-folder");
                saved.enabled = false;
                let detail_id = open_folder_control_id(&saved);
                let attach_id = Id::from("centeralsync-control-3:account-a:z");
                state.sets = vec![saved.clone()];
                state.selected = Some(saved.id.clone());
                state.available = vec![
                    available_space("account-a", "m"),
                    available_space("account-a", "z"),
                ];
                let mut ui = TestUi::build(
                    view(&state),
                    Size::new(width, 480.0),
                    Default::default(),
                    &mut renderer,
                );
                if change != "none" {
                    let task = if change == "detail" {
                        keyboard::focus(detail_id.clone())
                    } else {
                        keyboard::focus(attach_id.clone())
                    };
                    apply_focus_task(&mut ui, &renderer, task);
                    assert!(
                        observe(&mut ui, &renderer)
                            .focused
                            .iter()
                            .all(|(_, visible)| *visible)
                    );
                }
                let cache = ui.into_cache();
                drop(update(&mut state, Message::Tick));
                assert!(state.busy && state.syncing);
                // Rebuild the real temporarily-disabled state before its result.
                let ui = TestUi::build(view(&state), Size::new(width, 480.0), cache, &mut renderer);
                let cache = ui.into_cache();
                let mut loaded = Loaded {
                    pending: Ok(Vec::new()),
                    account_id: Some("account-a".into()),
                    sets: vec![saved],
                    groups: vec![],
                    available: vec![
                        available_space("account-a", "m"),
                        available_space("account-a", "z"),
                    ],
                    online: true,
                    error: None,
                };
                match change {
                    "remove" => {
                        loaded.available.pop();
                    }
                    "account" => {
                        loaded.account_id = Some("account-b".into());
                        loaded.available = vec![available_space("account-b", "z")];
                    }
                    "saved-insert" => {
                        for index in (0..8).rev() {
                            let id = format!("earlier-{index}");
                            loaded.sets.insert(0, saved_space(&id, "Earlier", &id));
                        }
                    }
                    "unchanged" => {}
                    _ => {
                        for index in (0..8).rev() {
                            loaded
                                .available
                                .insert(0, available_space("account-a", &format!("a-{index}")));
                        }
                    }
                }
                let task = complete_background_discovery(&mut state, Ok(loaded), Instant::now());
                let mut ui =
                    TestUi::build(view(&state), Size::new(width, 480.0), cache, &mut renderer);
                let before = observe(&mut ui, &renderer);
                if matches!(change, "insert" | "saved-insert" | "moved-to-detail") {
                    // The retained identity is genuinely offscreen before the
                    // emitted operation, at the supported minimum height.
                    assert_eq!(
                        before.focused,
                        [(attach_id.clone(), false)],
                        "{change}/{width}"
                    );
                }
                if change == "unchanged" {
                    assert!(iced_runtime::task::into_stream(task).is_none());
                    assert_eq!(before.focused, [(attach_id.clone(), true)]);
                } else if change == "moved-to-detail" {
                    apply_focus_task(&mut ui, &renderer, keyboard::focus(detail_id.clone()));
                    let moved = observe(&mut ui, &renderer);
                    apply_focus_task(&mut ui, &renderer, task);
                    let after = observe(&mut ui, &renderer);
                    assert_eq!(after.focused, moved.focused);
                    assert_eq!(after.translations, moved.translations);
                    assert_eq!(
                        focused_ids(&mut ui, &renderer),
                        [Id::from(detail_id.clone())]
                    );
                } else {
                    apply_focus_task(&mut ui, &renderer, task);
                    let after = observe(&mut ui, &renderer);
                    if matches!(change, "insert" | "saved-insert") {
                        assert_eq!(
                            after.focused,
                            [(attach_id.clone(), true)],
                            "{change}/{width}"
                        );
                    } else {
                        assert_eq!(after.focused, before.focused, "{change}/{width}");
                        assert_eq!(after.translations, before.translations, "{change}/{width}");
                        if change == "detail" {
                            assert_eq!(
                                focused_ids(&mut ui, &renderer),
                                [Id::from(detail_id.clone())]
                            );
                        } else {
                            assert!(after.focused.is_empty(), "{change}/{width}");
                        }
                    }
                }
                let messages = press_enter(&mut ui, &mut renderer);
                match change {
                    "insert" | "saved-insert" | "unchanged" => assert!(
                        matches!(messages.as_slice(), [Message::Attach(row)] if row.account_id == "account-a" && row.id == "z"),
                        "{change}/{width}: {messages:?}",
                    ),
                    "detail" | "moved-to-detail" => assert!(
                        matches!(messages.as_slice(), [Message::OpenFolder(path)] if path == &PathBuf::from("saved-folder")),
                        "{change}/{width}: {messages:?}",
                    ),
                    _ => assert!(messages.is_empty(), "{change}/{width}: {messages:?}"),
                }
            }
        }
    }

    #[test]
    fn primary_labels_fix_default_active_and_hovered_contrast() {
        let theme = Theme::Light;
        for status in [button::Status::Active, button::Status::Hovered] {
            let original = button::primary(&theme, status);
            let Some(iced::Background::Color(background)) = original.background else {
                panic!("primary button has a solid background")
            };
            // Actual fallback colors: #FAFAFE on #5865F2 / #6B75FF.
            assert!(quantized_text_contrast(original.text_color, background) < 4.5);
            let corrected = primary_button_style(&theme, status);
            assert!(quantized_text_contrast(corrected.text_color, background) >= 4.5);
        }
    }

    #[test]
    fn primary_labels_preserve_system_surfaces_and_disabled_style() {
        for mut palette in [iced::theme::Palette::LIGHT, iced::theme::Palette::DARK] {
            for accent in [
                Color::from_rgb8(0x58, 0x65, 0xf2),
                Color::from_rgb8(0x00, 0x78, 0xd7),
                Color::from_rgb8(0xff, 0xe6, 0x00),
                Color::from_rgb8(0x14, 0x1e, 0x2d),
                Color::from_rgb8(0x8f, 0x6b, 0x80),
                Color::from_rgb8(0xff, 0x00, 0xff),
                Color::from_rgb8(0x00, 0xff, 0xff),
                Color::BLACK,
                Color::WHITE,
            ] {
                palette.primary = accent;
                let theme = Theme::custom("Primary contrast regression", palette);
                for status in [
                    button::Status::Active,
                    button::Status::Hovered,
                    button::Status::Pressed,
                ] {
                    let original = button::primary(&theme, status);
                    let corrected = primary_button_style(&theme, status);
                    let Some(iced::Background::Color(background)) = original.background else {
                        panic!("primary button has a solid background")
                    };
                    assert_eq!(background.a, 1.0);
                    assert!(quantized_text_contrast(corrected.text_color, background) >= 4.5);
                    assert_eq!(
                        corrected,
                        button::Style {
                            text_color: corrected.text_color,
                            ..original
                        }
                    );
                    if quantized_text_contrast(original.text_color, background) >= 4.6 {
                        assert_eq!(corrected.text_color, original.text_color);
                    }
                }
                assert_eq!(
                    primary_button_style(&theme, button::Status::Disabled),
                    button::primary(&theme, button::Status::Disabled)
                );
                assert_eq!(theme.palette().primary, accent);
            }
        }
    }

    #[test]
    fn busy_sync_progress_contrast_preserves_other_button_styles() {
        for mut palette in [iced::theme::Palette::LIGHT, iced::theme::Palette::DARK] {
            for accent in [
                Color::from_rgb8(0x58, 0x65, 0xf2),
                Color::from_rgb8(0x00, 0x78, 0xd7),
                Color::from_rgb8(0xff, 0xe6, 0x00),
                Color::from_rgb8(0x14, 0x1e, 0x2d),
                Color::from_rgb8(0x8f, 0x6b, 0x80),
                Color::BLACK,
                Color::WHITE,
            ] {
                palette.primary = accent;
                let theme = Theme::custom("Sync progress contrast regression", palette);
                let disabled = primary_button_style(&theme, button::Status::Disabled);
                let progress =
                    sync_button_style(&theme, button::Status::Disabled, "Syncing…", false);
                let Some(iced::Background::Color(background)) = progress.background else {
                    panic!("sync progress must have a solid background")
                };
                assert_eq!(background.a, 1.0);
                assert_eq!(progress.text_color.a, 1.0);
                assert!(quantized_text_contrast(progress.text_color, background) >= 4.5);
                assert_eq!(
                    progress,
                    button::Style {
                        background: progress.background,
                        text_color: progress.text_color,
                        ..disabled
                    }
                );
                for status in [
                    button::Status::Active,
                    button::Status::Hovered,
                    button::Status::Pressed,
                    button::Status::Disabled,
                ] {
                    for (label, discovering) in [
                        ("Sync", false),
                        ("Sync paused", false),
                        ("Checking Centeral…", true),
                        ("Syncing…", true),
                    ] {
                        assert_eq!(
                            sync_button_style(&theme, status, label, discovering),
                            primary_button_style(&theme, status),
                            "{label}/{discovering}/{status:?}",
                        );
                    }
                    if status != button::Status::Disabled {
                        assert_eq!(
                            sync_button_style(&theme, status, "Syncing…", false),
                            primary_button_style(&theme, status),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn readable_busy_sync_retains_focus_and_rejects_repeat_activation() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::Focusable;

        struct Bounds {
            id: Id,
            bounds: Option<Rectangle>,
        }
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if id == Some(&self.id) {
                    self.bounds = Some(bounds);
                }
            }
        }

        let mut renderer = focus_test_renderer();
        for dark in [false, true] {
            let (mut state, task) = boot();
            drop(task);
            state.system_dark = dark;
            let outcome = existing_space_outcome();
            let set = &outcome.loaded.sets[0];
            let id = format!("centeralsync-control-4:{}:{:?}", set.id, set.account_id);
            drop(update(
                &mut state,
                Message::Loaded(Ok(outcome.loaded.clone())),
            ));
            assert!(state.notice.is_none());
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(id.clone()));
            let messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(messages.as_slice(), [Message::Sync(target)] if target == &set.id));
            let cache = ui.into_cache();
            for message in messages {
                drop(update(&mut state, message));
            }

            assert!(state.busy && state.syncing && !state.discovering);
            assert_eq!(sync_action_label(&state, set), "Syncing…");
            assert!(state.notice.is_none());
            let mut ui = test_ui(&state, cache, &mut renderer);
            assert_eq!(focused_ids(&mut ui, &renderer), [Id::from(id.clone())]);
            assert!(press_enter(&mut ui, &mut renderer).is_empty());
            let mut bounds = Bounds {
                id: Id::from(id.clone()),
                bounds: None,
            };
            ui.operate(&renderer, &mut bounds);
            let center = bounds
                .bounds
                .expect("the focused sync control exists")
                .center();
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(center),
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty(), "readable progress must stay disabled");
            let cache = ui.into_cache();
            drop(update(&mut state, Message::Synced(Ok(outcome.clone()))));
            assert!(!state.busy && !state.syncing);
            let mut ui = test_ui(&state, cache, &mut renderer);
            apply_focus_task(&mut ui, &renderer, keyboard::focus(id));
            let messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(messages.as_slice(), [Message::Sync(target)] if target == &set.id));
        }
    }

    #[test]
    fn primary_contrast_accounts_for_pixel_rounding_and_crossover() {
        let blue = Color::from_rgb8(0x58, 0x65, 0xf2);
        let near_white = Color::from_rgb(0.989_233_2, 0.989_233_2, 0.989_233_2);
        assert!(near_white.relative_contrast(blue) > 4.5);
        assert!(quantized_text_contrast(near_white, blue) < 4.5);
        let windows_blue = Color::from_rgb8(0x00, 0x78, 0xd7);
        assert!(quantized_text_contrast(Color::WHITE, windows_blue) < 4.5);
        assert!(quantized_text_contrast(Color::BLACK, windows_blue) >= 4.5);
        let crossover = Color::from_rgb8(0x8f, 0x6b, 0x80);
        let best = quantized_text_contrast(Color::BLACK, crossover)
            .max(quantized_text_contrast(Color::WHITE, crossover));
        assert!(best >= 4.5);
        assert!(best < 4.6, "foreground alone cannot always reach 4.6");
    }

    #[test]
    fn muted_labels_are_readable_on_their_actual_neutral_surfaces() {
        let original_dark = Color::from_rgb8(0x9d, 0xa5, 0xae);
        let captured_dark_surface = Color::from_rgb8(0x43, 0x47, 0x4e);
        // The 13 px dark empty-state description was only 3.745:1.
        assert!(quantized_text_contrast(original_dark, captured_dark_surface) < 4.5);

        let (mut state, _) = boot();
        for dark in [false, true] {
            state.system_dark = dark;
            let current_theme = theme(&state);
            let palette = current_theme.extended_palette();
            let requested = if dark {
                original_dark
            } else {
                Color::from_rgb8(0x53, 0x5b, 0x63)
            };
            // Base backs sidebar labels; weak backs descriptions and paths;
            // strong backs selected sidebar items and the detail notice.
            for surface in [
                palette.background.base.color,
                palette.background.weak.color,
                palette.background.strong.color,
            ] {
                let corrected = muted_color(&state, &current_theme, surface);
                assert!(quantized_text_contrast(corrected, surface) >= 4.5);
                if requested.relative_contrast(surface) >= 4.6 {
                    assert_eq!(corrected, requested);
                }
            }
            let raised = palette.background.weak.color;
            let corrected = muted_color(&state, &current_theme, raised);
            if dark {
                assert_eq!(raised.into_rgba8(), captured_dark_surface.into_rgba8());
                assert_ne!(corrected, requested);
            } else {
                // The existing light description already passed at 5.127:1.
                assert_eq!(corrected, requested);
            }
        }
    }

    #[test]
    fn enabled_status_text_and_placeholders_are_readable_in_system_themes() {
        let (mut state, _) = boot();
        for dark in [false, true] {
            state.system_dark = dark;
            for accent in [
                Color::BLACK,
                Color::WHITE,
                Theme::Light.palette().primary,
                Theme::Dark.palette().primary,
                Color::from_rgb8(0, 120, 215),
                Color::from_rgb8(255, 230, 0),
                Color::from_rgb8(20, 30, 45),
            ] {
                state.accent = accent;
                let theme = theme(&state);
                let palette = theme.extended_palette();
                for requested in [accent, theme.palette().danger] {
                    let color = readable_neutral_text(&theme, requested);
                    for surface in [
                        palette.background.base,
                        palette.background.weak,
                        palette.background.strong,
                    ] {
                        assert!(color.relative_contrast(surface.color) >= 4.5);
                    }
                }
                for status in [
                    text_input::Status::Active,
                    text_input::Status::Hovered,
                    text_input::Status::Focused { is_hovered: false },
                    text_input::Status::Focused { is_hovered: true },
                ] {
                    let original = text_input::default(&theme, status);
                    let style = name_input_style(&theme, status);
                    let iced::Background::Color(background) = style.background else {
                        panic!("default input is a solid surface")
                    };
                    assert!(style.placeholder.relative_contrast(background) >= 4.5);
                    if matches!(status, text_input::Status::Focused { .. }) {
                        let surfaces = [background, palette.background.weak.color];
                        for surface in surfaces {
                            assert!(quantized_text_contrast(style.border.color, surface) >= 3.0);
                        }
                        if surfaces.into_iter().all(|surface| {
                            quantized_text_contrast(original.border.color, surface) >= 3.0
                        }) {
                            assert_eq!(style.border, original.border, "preserve readable accents");
                        } else {
                            assert_eq!(style.border.color, palette.background.base.text);
                            assert_eq!(style.border.width, 2.0);
                            assert_eq!(style.border.radius, original.border.radius);
                            assert_ne!(
                                style.border,
                                text_input::default(&theme, text_input::Status::Hovered,).border,
                                "focus must remain distinct from hover"
                            );
                        }
                        if (dark && accent == Color::BLACK) || (!dark && accent == Color::WHITE) {
                            assert_ne!(
                                style.border, original.border,
                                "the actual dark/black and light/white accent defects must change"
                            );
                        }
                    } else {
                        assert_eq!(style.border, original.border);
                    }
                    assert_eq!(
                        style,
                        text_input::Style {
                            placeholder: style.placeholder,
                            border: style.border,
                            ..original
                        }
                    );
                }
                assert_eq!(
                    name_input_style(&theme, text_input::Status::Disabled),
                    text_input::default(&theme, text_input::Status::Disabled)
                );
                assert_eq!(theme.palette().primary, accent);
            }
        }
    }

    #[test]
    fn same_provider_failure_is_presented_once() {
        let failure = centeralsync_core::Error::CenteralUnavailable.to_string();
        assert_eq!(
            join_distinct_errors([failure.clone(), failure.clone()]),
            Some(failure)
        );
    }

    #[test]
    fn distinct_discovery_failures_remain_visible() {
        assert_eq!(
            join_distinct_errors([
                "groups could not be loaded".into(),
                "shared folders could not be loaded".into(),
            ]),
            Some("groups could not be loaded; shared folders could not be loaded".into())
        );
        assert_eq!(join_distinct_errors([]), None);
    }

    #[test]
    fn offline_folder_choice_remains_available_for_later_sync() {
        let (mut state, _) = boot();
        state.busy = false;
        assert!(!state.online);
        let _ = update(&mut state, Message::Add);
        assert!(state.creating);
        assert!(state.form_error.is_none());
        let _ = update(&mut state, Message::CancelAdd);
        assert!(!state.creating);
    }

    #[test]
    fn local_configuration_errors_keep_offline_status_and_the_editable_draft() {
        // add_set/attach_set return these local errors before sync or discovery.
        for (name, error) in [
            (
                "Another space".to_owned(),
                centeralsync_core::Error::Centeral(
                    "this folder is already attached to a sync space".into(),
                ),
            ),
            ("x".repeat(241), centeralsync_core::Error::SyncNameTooLong),
        ] {
            let (mut state, _) = boot();
            state.busy = false;
            let existing = saved_space("existing", "Existing", "same-folder");
            state.sets.push(existing.clone());
            state.selected = Some(existing.id.clone());
            let _ = update(&mut state, Message::Add);
            let _ = update(&mut state, Message::DraftName(name.clone()));
            // A previously selected group may remain in an offline draft.
            state.draft_groups.insert("group".into());
            let _ = update(&mut state, Message::ChooseFolder);
            let generation = state.form_generation;
            let _ = update(
                &mut state,
                Message::FolderChosen(generation, Some(existing.local_root.clone())),
            );
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            let error = error.to_string();
            let _ = update(
                &mut state,
                Message::Configured(generation, Err(error.clone())),
            );

            assert!(!state.online, "local validation cannot prove connectivity");
            assert!(!state.busy);
            assert!(state.form_operation.is_none());
            assert!(state.creating);
            assert_eq!(state.draft_name, name);
            assert!(state.draft_groups.contains("group"));
            assert_eq!(state.form_error.as_deref(), Some(error.as_str()));
            assert_eq!(state.notice.as_deref(), Some(error.as_str()));
            assert_eq!(state.draft_path.as_ref(), Some(&existing.local_root));
            assert_eq!(state.sets, vec![existing]);
            assert_eq!(state.selected.as_deref(), Some("existing"));
            let draft_path = state.draft_path.clone();
            let cancelled = update(&mut state, Message::CancelAdd);
            assert_eq!(cancelled.units(), 1, "cancel only returns keyboard focus");
            assert!(!state.creating && !state.busy && state.form_operation.is_none());
            assert!(state.form_error.is_none() && state.pending_attach.is_none());
            assert_eq!(state.draft_name, name);
            assert_eq!(state.draft_path, draft_path);
            assert!(state.draft_groups.contains("group"));
            assert_eq!(state.notice.as_deref(), Some(error.as_str()));
        }
    }

    #[test]
    fn configuration_error_keeps_context_when_its_form_is_not_owned() {
        for replacement_form in [false, true] {
            let (mut state, _) = boot();
            state.busy = false;
            drop(update(&mut state, Message::Add));
            drop(update(&mut state, Message::DraftName("Previous".into())));
            drop(update(&mut state, Message::ChooseFolder));
            let generation = state.form_generation;
            drop(update(
                &mut state,
                Message::FolderChosen(generation, Some("previous-folder".into())),
            ));
            let before = responsive_discovery_snapshot(&state);
            let stale = update(
                &mut state,
                Message::Configured(generation.wrapping_sub(1), Err("stale failure".into())),
            );
            assert_eq!(stale.units(), 0);
            assert_eq!(responsive_discovery_snapshot(&state), before);

            // Defensive ownership states: ordinary Cancel is blocked while saving.
            state.creating = replacement_form;
            if replacement_form {
                state.form_generation = state.form_generation.wrapping_add(1);
                state.draft_name = "Current draft".into();
                state.draft_path = Some("current-folder".into());
                state.form_error = Some("Current draft error".into());
            }
            let draft = (
                state.creating,
                state.form_generation,
                state.draft_name.clone(),
                state.draft_path.clone(),
                state.draft_groups.clone(),
                state.draft_account_id.clone(),
                state.form_error.clone(),
            );
            let completed = update(
                &mut state,
                Message::Configured(generation, Err("could not save".into())),
            );
            assert_eq!(completed.units(), 0, "an unowned form cannot take focus");
            assert!(!state.busy && state.form_operation.is_none());
            assert!(state.operation_label.is_none());
            assert_eq!(
                state.notice.as_deref(),
                Some("Previous (previous-folder): could not save")
            );
            assert_eq!(
                (
                    state.creating,
                    state.form_generation,
                    state.draft_name.clone(),
                    state.draft_path.clone(),
                    state.draft_groups.clone(),
                    state.draft_account_id.clone(),
                    state.form_error.clone(),
                ),
                draft
            );
        }
    }

    #[test]
    fn errors_only_downgrade_connectivity_until_loaded_confirms_it_again() {
        let (mut state, _) = boot();
        let _ = update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        );
        assert!(state.online);
        let error = centeralsync_core::Error::UnknownSet("removed".into()).to_string();
        let _ = update(&mut state, Message::Synced(Err(error.clone())));
        assert!(
            state.online,
            "a local failure preserves the last known status"
        );
        assert_eq!(state.notice.as_deref(), Some(error.as_str()));

        let unavailable = centeralsync_core::Error::CenteralUnavailable.to_string();
        let _ = update(&mut state, Message::Synced(Err(unavailable.clone())));
        assert!(!state.online);
        assert_eq!(state.notice.as_deref(), Some(unavailable.as_str()));
        let _ = update(&mut state, Message::Synced(Err(error)));
        assert!(
            !state.online,
            "a later local failure cannot restore connectivity"
        );

        let _ = update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        );
        assert!(state.online);
        assert!(state.notice.is_none());
    }

    #[test]
    fn form_operation_preserves_existing_selection_and_add_draft() {
        let (mut state, _) = boot();
        state.form_operation = Some(FormOperation::Choosing(state.form_generation));
        state.selected = Some("existing".into());
        state.creating = true;
        state.draft_name = "unsaved".into();
        let reviewed = saved_space("existing", "Existing", "folder");
        state.sets.push(reviewed.clone());
        let _ = update(&mut state, Message::Remove(reviewed));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("stale".into()));
        assert_eq!(state.selected.as_deref(), Some("existing"));
        assert_eq!(state.draft_name, "unsaved");
        assert!(state.creating);
    }

    fn saved_space(id: &str, name: &str, folder: &str) -> SyncSet {
        SyncSet {
            account_id: Some("account-a".into()),
            id: id.into(),
            name: name.into(),
            local_root: PathBuf::from(folder),
            group_ids: vec![],
            enabled: true,
            mode: centeralsync_core::SyncMode::SendReceive,
            resource_creation_pending: false,
            last_sync_ms: None,
            preserved_copies: vec![],
        }
    }

    #[test]
    fn queued_remove_requires_the_displayed_configuration_and_accepts_later_progress() {
        fn reject(state: &mut State, queued: &Message) {
            let generation = state.auto_sync.generation;
            let task = update(state, queued.clone());
            assert!(iced_runtime::task::into_stream(task).is_none());
            assert!(!state.busy);
            assert!(state.operation_label.is_none() && state.pending_control.is_none());
            assert_eq!(state.auto_sync.generation, generation);
        }

        let (mut state, _) = boot();
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets[0].account_id = None;
        let original = loaded.sets[0].clone();
        let other = saved_space("other", "Other", "other-folder");
        loaded.sets.push(other.clone());
        drop(update(&mut state, Message::Loaded(Ok(loaded.clone()))));
        let queued = {
            let mut renderer = focus_test_renderer();
            let mut ui = test_ui(&state, Default::default(), &mut renderer);
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus(remove_control_id(&original)),
            );
            let mut messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(messages.as_slice(), [Message::Remove(row)] if row == &original));
            messages.remove(0)
        };

        drop(update(&mut state, Message::Add));
        assert!(state.creating);
        assert_eq!(selected_set(&state), Some(&original));
        reject(&mut state, &queued);
        drop(update(&mut state, Message::CancelAdd));

        let review = AccountConfirmation {
            set: original.clone(),
            account_id: loaded.account_id.clone().unwrap(),
        };
        drop(update(&mut state, Message::ReviewAccount(review)));
        assert!(state.account_review.is_some());
        reject(&mut state, &queued);
        drop(update(&mut state, Message::CancelAdd));

        drop(update(&mut state, Message::Select(other.id.clone())));
        reject(&mut state, &queued);
        assert_eq!(selected_set(&state), Some(&other));

        loaded.sets[0].name = "Renamed since review".into();
        drop(update(&mut state, Message::Loaded(Ok(loaded.clone()))));
        drop(update(&mut state, Message::Select(original.id.clone())));
        reject(&mut state, &queued);
        assert_eq!(selected_set(&state), Some(&loaded.sets[0]));

        let mut progressed = original.clone();
        progressed.last_sync_ms = Some(1234);
        progressed
            .preserved_copies
            .push("preserved/prior.txt".into());
        loaded.sets[0] = progressed.clone();
        drop(update(&mut state, Message::Loaded(Ok(loaded))));
        let task = update(&mut state, queued);
        assert!(iced_runtime::task::into_stream(task).is_some());
        assert!(state.busy && state.pending_control.is_some());
        assert_eq!(selected_set(&state), Some(&progressed));
    }

    #[test]
    fn held_remove_press_is_cancelled_on_rename_and_survives_progress() {
        let reviewed = saved_space("space-a", "Work", "folder Ω/original");
        let mut renamed = reviewed.clone();
        renamed.name = "New name".into();
        let mut progressed = reviewed.clone();
        progressed.last_sync_ms = Some(1234);
        progressed
            .preserved_copies
            .push("preserved/prior.txt".into());

        for (replacement, keep_press) in [(&renamed, false), (&progressed, true)] {
            let (focused, messages) = keyboard::tests::probe_replacement_release(
                remove_control_id(&reviewed),
                remove_control_id(replacement),
            );
            assert_eq!(focused, keep_press);
            if keep_press {
                assert_eq!(messages, [7]);
            } else {
                assert!(messages.is_empty());
            }
        }
    }

    #[test]
    fn open_folder_press_cannot_retarget_after_selection_or_root_replacement() {
        fn check(original: &SyncSet, replacement: &SyncSet, should_activate: bool) {
            // Exercise the stock button's retained press through the shared
            // keyboard wrapper using the production detail-control IDs.
            let (focused, messages) = keyboard::tests::probe_replacement_release(
                open_folder_control_id(original),
                open_folder_control_id(replacement),
            );
            assert_eq!(focused, should_activate);
            if should_activate {
                assert_eq!(messages, [7]);
            } else {
                assert!(messages.is_empty());
            }
        }

        let original = saved_space("space-a", "Work", "folder Ω/original");
        check(&original, &original, true);
        let mut renamed = original.clone();
        renamed.name = "Updated display name".into();
        check(&original, &renamed, true);
        let mut selected = original.clone();
        selected.id = "space-b".into();
        check(&original, &selected, false);
        let mut reattached = original.clone();
        reattached.local_root = "folder Ω/replacement".into();
        check(&original, &reattached, false);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut non_unicode = original.clone();
            non_unicode.local_root = std::ffi::OsString::from_vec(b"folder/\xff".to_vec()).into();
            let mut different = non_unicode.clone();
            different.local_root = std::ffi::OsString::from_vec(b"folder/\xfe".to_vec()).into();
            assert_eq!(
                non_unicode.local_root.to_string_lossy(),
                different.local_root.to_string_lossy()
            );
            check(&non_unicode, &non_unicode, true);
            check(&non_unicode, &different, false);
        }
    }

    #[test]
    fn sync_error_labels_use_names_and_disambiguate_duplicate_folders() {
        let sets = vec![
            saved_space("internal-a", "Picker Ω space", "Documents Ω space"),
            saved_space("internal-b", "Work", "first/work"),
            saved_space("internal-c", "Work", "second/work"),
        ];
        assert_eq!(
            sync_targets(&sets, Some("account-a")),
            vec![
                ("internal-a".into(), "Picker Ω space".into()),
                ("internal-b".into(), "Work (first/work)".into()),
                ("internal-c".into(), "Work (second/work)".into()),
            ]
        );
        let mut disabled = sets;
        disabled[2].enabled = false;
        assert_eq!(sync_targets(&disabled, Some("account-a")).len(), 2);
        assert_eq!(
            sync_targets(&disabled, Some("account-a"))[1].1,
            "Work (first/work)"
        );
    }

    fn editing_space(attaching: bool) -> State {
        let (mut state, _) = boot();
        state.account_id = Some("account-a".into());
        state.groups = vec![
            admin_group("group", "account-a"),
            admin_group("later", "account-a"),
        ];
        state.busy = false;
        state.discovering = false;
        state.sets = vec![saved_space("existing", "Existing", "folder")];
        if attaching {
            let _ = update(
                &mut state,
                Message::Attach(AvailableSet {
                    can_write: None,
                    account_id: "account-a".into(),
                    id: "shared".into(),
                    name: "Shared".into(),
                }),
            );
            let _ = update(&mut state, Message::ChooseFolder);
            let generation = state.form_generation;
            let _ = update(&mut state, Message::FolderChosen(generation, None));
        } else {
            let _ = update(&mut state, Message::Add);
        }
        let _ = update(&mut state, Message::DraftName("unsaved Ω".into()));
        let _ = update(&mut state, Message::ToggleGroup("group".into(), true));
        state.form_error = Some("keep visible".into());
        state
    }

    #[test]
    fn reopening_add_preserves_create_and_attach_drafts_during_background_sync() {
        for attaching in [false, true] {
            for syncing in [false, true] {
                let mut state = editing_space(attaching);
                state.selected = Some("existing".into());
                if syncing {
                    let _ = update(&mut state, Message::ChooseFolder);
                    let generation = state.form_generation;
                    let _ = update(
                        &mut state,
                        Message::FolderChosen(generation, Some("retry-folder".into())),
                    );
                    let _ = update(
                        &mut state,
                        Message::Configured(generation, Err("retry failed".into())),
                    );
                    assert!(
                        state
                            .form_error
                            .as_deref()
                            .unwrap()
                            .contains("retry failed")
                    );
                    let _ = update(&mut state, Message::Sync("existing".into()));
                }
                let form_error = state.form_error.clone();
                let generation = state.form_generation;
                let groups = state.draft_groups.clone();
                let operation_label = state.operation_label.clone();
                let attach = state
                    .pending_attach
                    .as_ref()
                    .map(|available| (available.id.clone(), available.name.clone()));

                for _ in 0..2 {
                    let _ = update(&mut state, Message::Add);
                    assert!(state.creating);
                    assert_eq!(state.selected.as_deref(), Some("existing"));
                    assert_eq!(state.form_generation, generation);
                    assert!(state.form_operation.is_none());
                    assert_eq!(state.draft_name, "unsaved Ω");
                    assert_eq!(state.draft_groups, groups);
                    assert_eq!(state.form_error, form_error);
                    assert_eq!(state.busy, syncing);
                    assert_eq!(state.syncing, syncing);
                    assert_eq!(state.operation_label, operation_label);
                    assert_eq!(
                        state
                            .pending_attach
                            .as_ref()
                            .map(|available| (available.id.clone(), available.name.clone())),
                        attach
                    );
                }
                if syncing {
                    let _ = update(&mut state, Message::Synced(Ok(existing_space_outcome())));
                }
                let _ = update(&mut state, Message::ChooseFolder);
                let retry_generation = state.form_generation;
                assert_ne!(retry_generation, generation);
                assert_eq!(
                    state.form_operation,
                    Some(FormOperation::Choosing(retry_generation))
                );
                let _ = update(&mut state, Message::FolderChosen(generation, None));
                assert_eq!(
                    state.form_operation,
                    Some(FormOperation::Choosing(retry_generation)),
                    "a previous chooser result cannot cancel the preserved draft's retry"
                );
                assert!(state.busy);
                assert_eq!(state.draft_name, "unsaved Ω");
                assert_eq!(state.draft_groups, groups);
                assert_eq!(state.pending_attach.is_some(), attaching);
            }
        }
    }

    #[test]
    fn responsive_and_discovery_changes_preserve_the_actual_form_input_focus() {
        use iced::advanced::widget::{Tree, tree};
        type InputState = iced::widget::text_input::State<
            <iced::Renderer as iced::advanced::text::Renderer>::Paragraph,
        >;
        fn diff_and_layout(state: &State, tree: &mut Tree, renderer: &iced::Renderer) {
            let mut root = view(state);
            tree.diff(root.as_widget());
            // Responsive creates and reconciles its child tree during layout.
            let limits = layout::Limits::new(Size::ZERO, Size::new(state.width, 480.0));
            let _ = root.as_widget_mut().layout(tree, renderer, &limits);
        }

        fn name_input(tree: &mut Tree) -> Option<&mut InputState> {
            if tree.tag == tree::Tag::of::<InputState>() {
                return Some(tree.state.downcast_mut::<InputState>());
            }
            tree.children.iter_mut().find_map(name_input)
        }

        let renderer = focus_test_renderer();
        for attaching in [false, true] {
            let mut state = editing_space(attaching);
            let _ = update(&mut state, Message::Resized(849.0));
            let mut tree = Tree::empty();
            diff_and_layout(&state, &mut tree, &renderer);
            name_input(&mut tree).unwrap().focus();
            name_input(&mut tree).unwrap().select_range(1, 4);
            let selection = name_input(&mut tree).unwrap().cursor();
            // Appending/removing feedback must not remount or reset the existing input.
            // This isolates tree retention from Configured's intentional refocus operation.
            for error in [None, Some("New save failure"), None, Some("keep visible")] {
                state.form_error = error.map(str::to_owned);
                diff_and_layout(&state, &mut tree, &renderer);
                let input = name_input(&mut tree).unwrap();
                assert!(input.is_focused());
                assert_eq!(input.cursor(), selection);
                assert_eq!(state.draft_name, "unsaved Ω");
                assert!(state.draft_groups.contains("group"));
                assert_eq!(state.pending_attach.is_some(), attaching);
            }
            for (width, attached, available) in [
                (850.0, true, false),
                (849.0, true, false),
                (850.0, true, false),
                (850.0, false, false),
                (850.0, false, true),
                (849.0, false, true),
                (850.0, false, true),
                (850.0, false, false),
                (849.0, false, false),
                (849.0, true, false),
                (850.0, true, false),
            ] {
                let _ = update(&mut state, Message::Resized(width));
                let _ = update(
                    &mut state,
                    Message::Loaded(Ok(Loaded {
                        pending: Ok(Vec::new()),
                        account_id: Some("account-a".into()),
                        sets: if attached {
                            vec![saved_space("existing", "Existing", "folder")]
                        } else {
                            vec![]
                        },
                        groups: vec![],
                        available: if available {
                            vec![AvailableSet {
                                can_write: None,
                                account_id: "account-a".into(),
                                id: "shared".into(),
                                name: "Shared".into(),
                            }]
                        } else {
                            vec![]
                        },
                        online: true,
                        error: None,
                    })),
                );
                diff_and_layout(&state, &mut tree, &renderer);
                assert!(
                    name_input(&mut tree).unwrap().is_focused(),
                    "form focus lost: attaching={attaching}, width={width}, attached={attached}, available={available}"
                );
                assert!(state.creating);
                assert_eq!(state.draft_name, "unsaved Ω");
                assert_eq!(state.pending_attach.is_some(), attaching);
            }
            let _ = update(&mut state, Message::CancelAdd);
            diff_and_layout(&state, &mut tree, &renderer);
            assert!(!state.creating);
            assert!(name_input(&mut tree).is_none());
        }
    }

    fn existing_space_outcome() -> SyncOutcome {
        SyncOutcome {
            loaded: Loaded {
                pending: Ok(Vec::new()),
                account_id: Some("account-a".into()),
                sets: vec![saved_space("existing", "Existing", "folder")],
                groups: vec![],
                available: vec![],
                online: true,
                error: None,
            },
            report: SyncReport::default(),
            error: None,
        }
    }

    #[test]
    fn automatic_sync_backoff_requires_complete_unchanged_current_scope() {
        let original = existing_space_outcome();
        let scope = SyncScope::new(original.loaded.account_id.as_deref(), &original.loaded.sets);
        assert!(quiet_full_sync(&scope, 1, &original));
        assert!(!quiet_full_sync(&scope, 0, &original));
        assert!(!quiet_full_sync(&scope, 2, &original));
        for cause in [
            "uploaded",
            "downloaded",
            "deleted-local",
            "deleted-remote",
            "conflict",
            "preserved",
            "sync-error",
            "reload-error",
            "offline",
            "account",
            "root",
            "groups",
            "disabled",
        ] {
            let mut outcome = original.clone();
            match cause {
                "uploaded" => outcome.report.uploaded = 1,
                "downloaded" => outcome.report.downloaded = 1,
                "deleted-local" => outcome.report.deleted_local = 1,
                "deleted-remote" => outcome.report.deleted_remote = 1,
                "conflict" => outcome.report.conflicts = 1,
                "preserved" => outcome.report.preserved_local.push("prior-copy".into()),
                "sync-error" => outcome.error = Some("target failed".into()),
                "reload-error" => outcome.loaded.error = Some("reload failed".into()),
                "offline" => outcome.loaded.online = false,
                "account" => outcome.loaded.account_id = Some("account-b".into()),
                "root" => outcome.loaded.sets[0].local_root = "replacement".into(),
                "groups" => outcome.loaded.sets[0].group_ids.push("new-group".into()),
                "disabled" => outcome.loaded.sets[0].enabled = false,
                _ => unreachable!(),
            }
            assert!(!quiet_full_sync(&scope, 1, &outcome), "{cause}");
        }
        let mut bookkeeping = original.clone();
        bookkeeping.loaded.sets[0].last_sync_ms = Some(1234);
        bookkeeping.loaded.sets[0]
            .preserved_copies
            .push("already-recorded".into());
        assert!(quiet_full_sync(&scope, 1, &bookkeeping));
        for disabled in [false, true] {
            let mut outcome = original.clone();
            if disabled {
                outcome.loaded.sets[0].enabled = false;
            } else {
                outcome.loaded.sets.clear();
            }
            let empty = SyncScope::new(outcome.loaded.account_id.as_deref(), &outcome.loaded.sets);
            assert!(!quiet_full_sync(&empty, 0, &outcome));
            assert!(!quiet_full_sync(&empty, 1, &outcome));
        }

        let (mut state, _) = boot();
        let mut now = Instant::now();
        drop(update_at(
            &mut state,
            Message::Loaded(Ok(original.loaded.clone())),
            now,
        ));
        drop(update_at(&mut state, Message::Tick, now));
        for seconds in [10, 20, 40, 60, 60] {
            let ticket = state
                .auto_sync
                .active
                .expect("an actual full-sync task was scheduled");
            now += Duration::from_secs(2);
            drop(update_at(
                &mut state,
                Message::AutoSynced(
                    ticket,
                    Ok(AutoSyncOutcome {
                        outcome: original.clone(),
                        quiet: quiet_full_sync(&scope, 1, &original),
                    }),
                ),
                now,
            ));
            assert!(!state.busy && !state.syncing);
            assert_eq!(state.auto_sync.due, now + Duration::from_secs(seconds));
            for offset in [0, 5, seconds - 1] {
                let task = update_at(&mut state, Message::Tick, now + Duration::from_secs(offset));
                assert!(iced_runtime::task::into_stream(task).is_none());
                assert!(
                    !state.busy,
                    "idle ticks cannot repeatedly start full-file reads"
                );
            }
            now += Duration::from_secs(seconds);
            let task = update_at(&mut state, Message::Tick, now);
            assert!(iced_runtime::task::into_stream(task).is_some());
            assert!(
                state.busy && state.syncing,
                "the capped deadline still makes progress"
            );
        }
        let ticket = state.auto_sync.active.unwrap();
        drop(update_at(
            &mut state,
            Message::AutoSynced(ticket, Err("scan failed".into())),
            now,
        ));
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(5));
        assert_eq!(state.auto_sync.due, now + Duration::from_secs(5));
        assert!(
            iced_runtime::task::into_stream(update_at(&mut state, Message::Tick, now)).is_none()
        );

        // An explicitly admitted single-folder action bypasses that deadline,
        // retaining its existing target label and busy-operation ownership.
        drop(update_at(&mut state, Message::Sync("existing".into()), now));
        assert!(state.busy && state.syncing);
        assert_eq!(
            state.single_sync_target,
            Some(("account-a".into(), "existing".into()))
        );
        assert!(state.auto_sync.active.is_none());
    }

    #[test]
    fn sync_hints_coalesce_without_restoring_stale_account_or_configuration_backoff() {
        let original = existing_space_outcome();
        let (mut state, _) = boot();
        let now = Instant::now();
        drop(update_at(
            &mut state,
            Message::Loaded(Ok(original.loaded.clone())),
            now,
        ));
        drop(update_at(&mut state, Message::Tick, now));
        let first = state.auto_sync.active.unwrap();
        for _ in 0..3 {
            drop(update_at(&mut state, Message::SyncAll, now));
            drop(update_at(&mut state, Message::Sync("existing".into()), now));
            assert_eq!(state.auto_sync.active, Some(first));
            assert!(state.auto_sync.pending && state.busy);
        }
        let quiet = || {
            Ok(AutoSyncOutcome {
                outcome: original.clone(),
                quiet: true,
            })
        };
        drop(update_at(
            &mut state,
            Message::AutoSynced(first, quiet()),
            now,
        ));
        let second = state
            .auto_sync
            .active
            .expect("the queued hint starts one follow-up");
        assert_ne!(second, first);
        assert!(!state.auto_sync.pending && state.busy);
        drop(update_at(
            &mut state,
            Message::AutoSynced(first, quiet()),
            now,
        ));
        assert_eq!(
            state.auto_sync.active,
            Some(second),
            "a duplicate cannot release the new owner"
        );
        drop(update_at(
            &mut state,
            Message::AutoSynced(second, quiet()),
            now,
        ));
        assert!(!state.busy && !state.auto_sync.pending);
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(10));

        // A hint arriving during ordinary reload also survives its completion.
        drop(update_at(&mut state, Message::Refresh, now));
        drop(update_at(&mut state, Message::SyncAll, now));
        assert!(state.auto_sync.pending);
        drop(update_at(
            &mut state,
            Message::Loaded(Ok(original.loaded.clone())),
            now,
        ));
        let active = state.auto_sync.active.unwrap();
        assert!(state.busy && !state.auto_sync.pending);
        let mut different_account = original.clone();
        different_account.loaded.account_id = Some("account-b".into());
        different_account.loaded.sets[0].account_id = Some("account-b".into());
        drop(update_at(&mut state, Message::SyncAll, now));
        drop(update_at(
            &mut state,
            Message::AutoSynced(
                active,
                Ok(AutoSyncOutcome {
                    outcome: different_account.clone(),
                    quiet: false,
                }),
            ),
            now,
        ));
        assert!(!state.busy && !state.auto_sync.pending);
        assert_eq!(state.account_id.as_deref(), Some("account-b"));
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(5));

        // Even the still-owned completion of an invalidated generation cannot
        // apply old account data or restore the old quiet deadline.
        drop(update_at(&mut state, Message::Tick, now));
        let stale = state.auto_sync.active.unwrap();
        state.auto_sync.reset(now);
        drop(update_at(
            &mut state,
            Message::AutoSynced(stale, quiet()),
            now,
        ));
        assert!(!state.busy);
        assert_eq!(state.account_id.as_deref(), Some("account-b"));
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(5));

        // Accepted configuration work resets scheduling; a hint for removed
        // targets cannot leak into the new empty configuration.
        let reviewed = selected_set(&state).unwrap().clone();
        drop(update_at(&mut state, Message::Remove(reviewed), now));
        drop(update_at(&mut state, Message::SyncAll, now));
        let mut empty = different_account.loaded;
        empty.sets.clear();
        drop(update_at(
            &mut state,
            Message::Removed(Ok(empty.clone())),
            now,
        ));
        assert!(!state.busy && !state.auto_sync.pending);
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(5));
        drop(update_at(&mut state, Message::Tick, now));
        assert!(
            state.busy && state.auto_sync.active.is_none(),
            "discovery is not a full scan"
        );
        drop(complete_background_discovery(&mut state, Ok(empty), now));
        assert_eq!(state.auto_sync.quiet_delay, Duration::from_secs(5));
    }

    #[test]
    fn background_sync_runs_during_add_and_attach_without_losing_edits_or_errors() {
        for attaching in [false, true] {
            for fails in [false, true] {
                let mut state = editing_space(attaching);
                let generation = state.form_generation;
                for message in [Message::Tick, Message::SyncAll] {
                    let _ = update(&mut state, message);
                    assert!(state.busy, "an open draft must not pause existing folders");
                    assert!(!state.discovering, "data sync has its own progress state");
                    assert!(state.form_operation.is_none());
                    let _ = update(
                        &mut state,
                        Message::DraftName("typing during sync Ω".into()),
                    );
                    let _ = update(&mut state, Message::ToggleGroup("later".into(), true));
                    let _ = update(&mut state, Message::ToggleGroup("group".into(), false));
                    let _ = update(&mut state, Message::ChooseFolder);
                    assert!(
                        state.form_operation.is_none(),
                        "configuration stays serialized"
                    );
                    let result = if fails {
                        Err("background unavailable".into())
                    } else {
                        Ok(existing_space_outcome())
                    };
                    let _ = update(&mut state, Message::Synced(result));
                    assert!(!state.busy);
                    assert!(state.creating);
                    assert_eq!(state.form_generation, generation);
                    assert_eq!(state.draft_name, "typing during sync Ω");
                    assert!(state.draft_groups.contains("later"));
                    assert!(!state.draft_groups.contains("group"));
                    assert_eq!(state.form_error.as_deref(), Some("keep visible"));
                    assert_eq!(
                        state.pending_attach.as_ref().map(|set| set.id.as_str()),
                        attaching.then_some("shared")
                    );
                    assert_eq!(
                        state.notice.as_deref(),
                        Some(if fails {
                            "background unavailable"
                        } else {
                            "No changes needed on this device"
                        })
                    );
                }
            }
        }
    }

    #[test]
    fn cancel_remains_available_while_background_sync_finishes() {
        let mut state = editing_space(true);
        let _ = update(&mut state, Message::Tick);
        assert!(state.busy);
        let _ = update(&mut state, Message::CancelAdd);
        assert!(!state.creating);
        assert!(state.pending_attach.is_none());
        assert!(state.form_error.is_none());
        assert!(
            state.busy,
            "Cancel closes only the draft, not the existing sync"
        );
        let _ = update(&mut state, Message::Synced(Ok(existing_space_outcome())));
        assert!(!state.busy);
        assert!(!state.creating);
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("new draft".into()));
        let _ = update(&mut state, Message::Tick);
        assert!(state.busy);
        assert!(state.creating);
        assert_eq!(state.draft_name, "new draft");
    }

    #[test]
    fn own_chooser_and_create_keep_edits_locked_and_completion_owned() {
        for attaching in [false, true] {
            let mut state = editing_space(attaching);
            state
                .sets
                .push(saved_space("other", "Other", "other-folder"));
            state.selected = Some("existing".into());
            let draft_groups = state.draft_groups.clone();
            let _ = update(&mut state, Message::ChooseFolder);
            let generation = state.form_generation;
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Choosing(generation))
            );
            for message in [
                Message::Select("other".into()),
                Message::CancelAdd,
                Message::DraftName("discarded".into()),
                Message::ToggleGroup("later".into(), true),
                Message::Add,
            ] {
                let _ = update(&mut state, message);
            }
            assert!(state.busy);
            assert!(state.creating);
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.form_generation, generation);
            assert_eq!(state.draft_name, "unsaved Ω");
            assert_eq!(state.draft_groups, draft_groups);
            assert!(state.form_error.is_none());
            let _ = update(
                &mut state,
                Message::FolderChosen(generation, Some("new-folder".into())),
            );
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            for message in [
                Message::Select("other".into()),
                Message::CancelAdd,
                Message::DraftName("discarded".into()),
                Message::ToggleGroup("later".into(), true),
                Message::Add,
                Message::Tick,
            ] {
                let _ = update(&mut state, message);
            }
            assert!(state.busy);
            assert!(state.creating);
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.form_generation, generation);
            assert_eq!(state.draft_name, "unsaved Ω");
            assert_eq!(state.draft_groups, draft_groups);
            assert!(state.form_error.is_none());
            // An ordinary or duplicate chooser result cannot complete a form operation.
            let _ = update(&mut state, Message::Synced(Ok(existing_space_outcome())));
            let _ = update(&mut state, Message::FolderChosen(generation, None));
            assert_eq!(
                state.form_operation,
                Some(FormOperation::Saving(generation))
            );
            assert!(state.busy);
            let _ = update(
                &mut state,
                Message::Configured(generation, Err("create failed".into())),
            );
            assert!(!state.busy);
            assert!(state.form_operation.is_none());
            assert!(state.creating);
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.form_generation, generation);
            assert_eq!(state.draft_name, "unsaved Ω");
            assert_eq!(state.draft_groups, draft_groups);
            assert_eq!(state.form_error.as_deref(), Some("create failed"));
            assert_eq!(
                state.pending_attach.as_ref().map(|set| set.id.as_str()),
                attaching.then_some("shared")
            );
            let _ = update(&mut state, Message::ChooseFolder);
            let retry = state.form_generation;
            assert_ne!(retry, generation);
            let _ = update(
                &mut state,
                Message::FolderChosen(retry, Some("retry-folder".into())),
            );
            let mut outcome = existing_space_outcome();
            outcome
                .loaded
                .sets
                .push(saved_space("other", "Other", "other-folder"));
            let _ = update(&mut state, Message::Configured(retry, Ok(outcome)));
            assert!(!state.busy);
            assert!(!state.creating);
            assert!(state.pending_attach.is_none());
            assert!(state.form_operation.is_none());
            assert!(state.form_error.is_none());

            // Navigation resumes after configuration, including during ordinary sync.
            let _ = update(&mut state, Message::Tick);
            assert!(state.busy);
            assert!(state.form_operation.is_none());
            let _ = update(&mut state, Message::Select("other".into()));
            assert_eq!(state.selected.as_deref(), Some("other"));
            assert_eq!(state.form_generation, retry.wrapping_add(1));
            assert!(!state.creating);
            assert!(state.busy, "navigation must not interrupt background sync");
        }
    }

    #[test]
    fn stale_form_results_cannot_close_or_unlock_a_reopened_form() {
        let mut state = editing_space(false);
        let _ = update(&mut state, Message::ChooseFolder);
        let previous = state.form_generation;
        let _ = update(
            &mut state,
            Message::FolderChosen(previous, Some("first-folder".into())),
        );
        let _ = update(
            &mut state,
            Message::Configured(previous, Err("retry".into())),
        );
        let _ = update(&mut state, Message::CancelAdd);
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("replacement draft".into()));
        let _ = update(&mut state, Message::ChooseFolder);
        let current = state.form_generation;
        assert_ne!(current, previous);
        for result in [Ok(existing_space_outcome()), Err("stale error".into())] {
            let _ = update(&mut state, Message::Configured(previous, result));
            assert!(state.creating);
            assert!(state.busy);
            assert_eq!(state.form_operation, Some(FormOperation::Choosing(current)));
            assert_eq!(state.draft_name, "replacement draft");
            assert!(state.form_error.is_none());
        }
        let _ = update(
            &mut state,
            Message::FolderChosen(previous, Some("stale-folder".into())),
        );
        assert_eq!(state.form_operation, Some(FormOperation::Choosing(current)));
        let _ = update(&mut state, Message::FolderChosen(current, None));
        assert!(!state.busy);
        assert!(state.form_operation.is_none());
        assert!(state.creating);
        assert_eq!(state.draft_name, "replacement draft");
    }

    #[test]
    fn in_flight_background_sync_still_serializes_new_configuration() {
        for trigger in [
            Message::Tick,
            Message::SyncAll,
            Message::Sync("existing".into()),
        ] {
            for fails in [false, true] {
                let (mut state, _) = boot();
                state.account_id = Some("account-a".into());
                state.groups = vec![admin_group("group", "account-a")];
                state.busy = false;
                state.sets = vec![saved_space("existing", "Existing", "folder")];
                state.selected = Some("existing".into());
                let _ = update(&mut state, trigger.clone());
                let ticket = state.auto_sync.active;
                assert!(state.busy);
                assert!(state.syncing);

                // Opening a local draft does not start another filesystem operation.
                let _ = update(&mut state, Message::Add);
                let generation = state.form_generation;
                let _ = update(&mut state, Message::DraftName("new draft Ω".into()));
                let _ = update(&mut state, Message::ToggleGroup("group".into(), true));
                state.form_error = Some("keep visible".into());
                for message in [
                    Message::Attach(AvailableSet {
                        can_write: None,
                        account_id: "account-a".into(),
                        id: "shared".into(),
                        name: "Shared".into(),
                    }),
                    Message::ChooseFolder,
                    Message::Remove(state.sets[0].clone()),
                    Message::Sync("existing".into()),
                    Message::SyncAll,
                    Message::Refresh,
                    Message::Tick,
                ] {
                    let _ = update(&mut state, message);
                    assert!(state.busy);
                    assert!(state.syncing);
                    assert!(state.creating);
                    assert!(state.form_operation.is_none());
                    assert!(state.pending_attach.is_none());
                    assert_eq!(state.selected.as_deref(), Some("existing"));
                    assert_eq!(state.form_generation, generation);
                    assert_eq!(state.draft_name, "new draft Ω");
                    assert_eq!(state.draft_groups, BTreeSet::from(["group".into()]));
                    assert_eq!(state.form_error.as_deref(), Some("keep visible"));
                }
                let result = if fails {
                    Err("sync failed".into())
                } else {
                    Ok(existing_space_outcome())
                };
                let completion = match ticket {
                    Some(ticket) => Message::AutoSynced(
                        ticket,
                        result.map(|outcome| AutoSyncOutcome {
                            outcome,
                            quiet: false,
                        }),
                    ),
                    None => Message::Synced(result),
                };
                let _ = update(&mut state, completion);
                assert!(
                    state.busy && state.syncing,
                    "one busy-time SyncAll hint is retained"
                );
                let follow_up = state.auto_sync.active.unwrap();
                let _ = update(
                    &mut state,
                    Message::AutoSynced(
                        follow_up,
                        Ok(AutoSyncOutcome {
                            outcome: existing_space_outcome(),
                            quiet: false,
                        }),
                    ),
                );
                assert!(!state.busy);
                assert!(!state.syncing);
                assert!(state.creating);
                assert_eq!(state.form_generation, generation);
                assert_eq!(state.draft_name, "new draft Ω");
                assert_eq!(state.draft_groups, BTreeSet::from(["group".into()]));
                assert_eq!(state.form_error.as_deref(), Some("keep visible"));
                let _ = update(&mut state, Message::ChooseFolder);
                assert!(state.busy);
                assert!(!state.syncing);
                assert_eq!(
                    state.form_operation,
                    Some(FormOperation::Choosing(state.form_generation))
                );
            }
        }
    }

    #[test]
    fn loading_and_removal_keep_add_locked() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Add);
        assert!(state.busy);
        assert!(!state.syncing);
        assert!(!state.creating);
        let _ = update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        );
        for (message, completion) in [
            (
                Message::Refresh,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            ),
            (
                Message::Remove(state.sets[0].clone()),
                Message::Removed(Ok(existing_space_outcome().loaded)),
            ),
        ] {
            let _ = update(&mut state, message);
            let _ = update(&mut state, Message::Add);
            assert!(state.busy);
            assert!(!state.syncing);
            assert!(!state.creating);
            let _ = update(&mut state, completion);
            assert!(!state.busy);
            assert!(!state.syncing);
        }
    }

    #[test]
    fn failed_first_sync_keeps_saved_space_visible_for_retry() {
        let (mut state, _) = boot();
        state.creating = true;
        state.form_operation = Some(FormOperation::Saving(0));
        let set = SyncSet {
            account_id: Some("account-a".into()),
            id: "a".repeat(32),
            name: "saved".into(),
            local_root: PathBuf::from("folder"),
            group_ids: vec![],
            enabled: true,
            mode: centeralsync_core::SyncMode::SendReceive,
            resource_creation_pending: false,
            last_sync_ms: None,
            preserved_copies: vec![],
        };
        let _ = update(
            &mut state,
            Message::Configured(
                0,
                Ok(SyncOutcome {
                    loaded: Loaded {
                        pending: Ok(Vec::new()),
                        account_id: Some("account-a".into()),
                        sets: vec![set.clone()],
                        groups: vec![],
                        available: vec![],
                        online: false,
                        error: None,
                    },
                    report: SyncReport::default(),
                    error: Some("offline; retry".into()),
                }),
            ),
        );
        assert!(!state.busy);
        assert!(!state.creating);
        assert_eq!(state.selected.as_deref(), Some(set.id.as_str()));
        assert_eq!(state.notice.as_deref(), Some("offline; retry"));

        // Model a configuration save that already succeeded, followed by a
        // local reload failure. No filesystem failure or Provider is injected.
        for sync_failed in [false, true] {
            let existing = saved_space("existing", "Existing", "existing-folder");
            let mut saved = saved_space(&"b".repeat(32), "Saved Ω", "chosen-folder Ω");
            saved.group_ids = vec!["saved-group".into()];
            let saved_sets = vec![existing.clone(), saved.clone()];
            let result = if sync_failed {
                Err("first sync failed".into())
            } else {
                Ok(SyncReport {
                    uploaded: 1,
                    ..SyncReport::default()
                })
            };
            let outcome = saved_configuration_outcome(
                saved_sets.clone(),
                result,
                Err("local configuration reload failed".into()),
            );
            assert_eq!(outcome.report.changed(), usize::from(!sync_failed));
            assert!(outcome.loaded.account_id.is_none());
            assert!(!outcome.loaded.online);
            assert!(outcome.loaded.groups.is_empty());
            assert!(outcome.loaded.available.is_empty());
            assert_eq!(
                outcome
                    .loaded
                    .sets
                    .iter()
                    .map(|set| set.id.as_str())
                    .collect::<Vec<_>>(),
                ["existing", saved.id.as_str()]
            );
            let recovered = &outcome.loaded.sets[1];
            assert_eq!(recovered.id, "b".repeat(32));
            assert_eq!(recovered.name, "Saved Ω");
            assert_eq!(recovered.local_root, PathBuf::from("chosen-folder Ω"));
            assert_eq!(recovered.account_id.as_deref(), Some("account-a"));
            assert_eq!(recovered.group_ids, ["saved-group"]);
            assert!(recovered.enabled);
            assert!(recovered.last_sync_ms.is_none());
            assert!(recovered.preserved_copies.is_empty());
            let error = outcome.error.as_deref().unwrap();
            assert!(error.contains("Folder saved"));
            assert!(error.contains("local configuration reload failed"));
            assert!(error.contains("Refresh to reload before syncing"));
            assert_eq!(error.contains("first sync failed"), sync_failed);

            let (mut state, _) = boot();
            state.sets = vec![existing];
            state.selected = Some("existing".into());
            state.account_id = Some("account-a".into());
            state.online = true;
            state.creating = true;
            state.busy = true;
            state.form_generation = 7;
            state.form_operation = Some(FormOperation::Saving(7));
            state.draft_path = Some(saved.local_root.clone());
            let _ = update(&mut state, Message::Configured(7, Ok(outcome)));
            assert!(!state.creating && !state.busy);
            assert!(state.form_operation.is_none() && state.form_error.is_none());
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.sets[1].id, "b".repeat(32));
            assert!(state.account_id.is_none() && !state.online);
            assert!(!can_sync(&state.sets[1], state.account_id.as_deref()));
            let notice = state.notice.clone();
            assert!(
                notice
                    .as_deref()
                    .unwrap()
                    .contains("local configuration reload failed")
            );
            assert_eq!(
                notice.as_deref().unwrap().contains("first sync failed"),
                sync_failed
            );

            // A queued or repeated save cannot create another ID after success.
            let retry = update(&mut state, Message::RetrySave);
            assert!(iced_runtime::task::into_stream(retry).is_none());
            assert!(!state.creating && !state.busy);
            assert_eq!(state.form_generation, 7);
            assert!(state.form_operation.is_none());
            assert_eq!(state.sets.len(), 2);
            assert_eq!(state.sets[1].id, "b".repeat(32));
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.notice, notice);

            // Construct, but do not poll, the existing reload task. Only its
            // later successful result restores current account authority.
            let refresh = update(&mut state, Message::Refresh);
            assert!(iced_runtime::task::into_stream(refresh).is_some());
            assert!(state.busy && state.account_id.is_none());
            let _ = update(
                &mut state,
                Message::Loaded(Ok(Loaded {
                    pending: Ok(Vec::new()),
                    account_id: Some("account-a".into()),
                    sets: saved_sets,
                    groups: Vec::new(),
                    available: Vec::new(),
                    online: true,
                    error: None,
                })),
            );
            assert!(!state.busy && !state.creating);
            assert_eq!(state.selected.as_deref(), Some("existing"));
            assert_eq!(state.sets[1].id, "b".repeat(32));
            assert_eq!(state.account_id.as_deref(), Some("account-a"));
            assert!(state.online && state.notice.is_none());
            assert!(can_sync(&state.sets[1], state.account_id.as_deref()));
        }
    }

    #[test]
    fn completed_sync_reports_survive_local_reload_failure() {
        for aggregate in [false, true] {
            let original = saved_space("completed", "Completed", "completed-folder");
            let mut synced = original.clone();
            synced.last_sync_ms = Some(123);
            let mut saved_sets = vec![synced.clone()];
            if aggregate {
                let mut skipped = saved_space("other-account", "Other account", "other-folder");
                skipped.account_id = Some("account-b".into());
                saved_sets.push(skipped);
            }
            let prior_error = if aggregate {
                join_distinct_errors(
                    [Some("Other folder: sync failed".to_owned())]
                        .into_iter()
                        .chain([skipped_account_notice(&saved_sets, Some("account-a"))])
                        .flatten(),
                )
            } else {
                None
            };
            let report = SyncReport {
                uploaded: 2,
                downloaded: 3,
                deleted_local: 1,
                deleted_remote: 1,
                conflicts: 1,
                preserved_local: vec!["completed-folder/.kept-original.txt".into()],
            };
            let preserved = report.preserved_local.clone();
            let outcome = sync_outcome_after_reload(
                saved_sets.clone(),
                report,
                prior_error.clone(),
                Err("local configuration read failed".into()),
                "Local configuration could not be reloaded after the sync attempt",
            );
            assert_eq!(outcome.report.uploaded, 2);
            assert_eq!(outcome.report.downloaded, 3);
            assert_eq!(outcome.report.deleted_local, 1);
            assert_eq!(outcome.report.deleted_remote, 1);
            assert_eq!(outcome.report.conflicts, 1);
            assert_eq!(outcome.report.preserved_local, preserved);
            assert_eq!(outcome.loaded.sets, saved_sets);
            assert!(outcome.loaded.account_id.is_none() && !outcome.loaded.online);
            assert!(outcome.loaded.groups.is_empty() && outcome.loaded.available.is_empty());
            let error = outcome.error.as_deref().unwrap();
            assert!(error.contains("local configuration read failed"));
            assert!(error.contains("Refresh to reload before syncing"));
            if let Some(prior) = prior_error.as_deref() {
                assert!(error.contains(prior));
                assert!(error.contains("Other folder: sync failed"));
                assert!(error.contains("Not synced:"));
            }

            let (mut state, _) = boot();
            state.sets = vec![original];
            state.selected = Some(synced.id.clone());
            state.account_id = Some("account-a".into());
            state.online = true;
            state.busy = true;
            state.syncing = true;
            state.single_sync_target = if aggregate {
                None
            } else {
                Some(("account-a".into(), synced.id.clone()))
            };
            let _ = update(&mut state, Message::Synced(Ok(outcome)));
            assert!(!state.busy && !state.syncing);
            assert!(state.single_sync_target.is_none());
            assert_eq!(state.sets, saved_sets);
            assert_eq!(state.sets[0].last_sync_ms, Some(123));
            assert_eq!(state.selected.as_deref(), Some("completed"));
            assert!(state.account_id.is_none() && !state.online);
            assert!(!can_sync(&state.sets[0], state.account_id.as_deref()));
            let notice = state.notice.as_deref().unwrap();
            assert!(notice.contains("local configuration read failed"));
            assert!(notice.contains("kept 1 prior copy for review"));
            assert!(notice.contains("completed-folder/.kept-original.txt"));
            assert!(!notice.contains("No changes needed on this device"));
            assert!(!notice.contains("Folder saved"));
            if let Some(prior) = prior_error.as_deref() {
                assert!(notice.contains(prior));
            }

            // Construct but do not poll the existing refresh task. Only a later
            // successful load restores current account authority.
            let refresh = update(&mut state, Message::Refresh);
            assert!(iced_runtime::task::into_stream(refresh).is_some());
            assert!(state.busy && state.account_id.is_none() && !state.online);
            let _ = update(
                &mut state,
                Message::Loaded(Ok(Loaded {
                    pending: Ok(Vec::new()),
                    account_id: Some("account-a".into()),
                    sets: saved_sets,
                    groups: Vec::new(),
                    available: Vec::new(),
                    online: true,
                    error: None,
                })),
            );
            assert!(!state.busy && state.online);
            assert_eq!(state.account_id.as_deref(), Some("account-a"));
            assert!(can_sync(&state.sets[0], state.account_id.as_deref()));
            assert!(state.notice.is_none());
        }
    }

    #[test]
    fn active_sync_notice_is_historical_through_navigation_and_completion() {
        use iced::advanced::widget::Id;
        use iced_runtime::user_interface::Cache;

        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&Id>, _: Rectangle, value: &str) {
                self.0.push(value.to_owned());
            }
        }
        fn rendered_text(
            state: &State,
            cache: &mut Cache,
            renderer: &mut iced::Renderer,
        ) -> Vec<String> {
            let mut ui = test_ui(state, std::mem::take(cache), renderer);
            let mut texts = Texts::default();
            ui.operate(renderer, &mut texts);
            *cache = ui.into_cache();
            texts.0
        }

        let mut renderer = focus_test_renderer();
        for mode in ["success", "error", "preserved", "none"] {
            let (mut state, task) = boot();
            drop(task);
            let first = saved_space("first", "First", "first-folder");
            let mut target = saved_space("target", "Target", "target-folder");
            let mut previous = existing_space_outcome();
            if mode == "preserved" {
                target.preserved_copies = vec!["target-folder/.centeralsync-preserved-old".into()];
                previous.report.preserved_local.push("old.txt".into());
            }
            previous.loaded.sets = vec![first.clone(), target.clone()];
            drop(update(
                &mut state,
                Message::Loaded(Ok(previous.loaded.clone())),
            ));
            // Complete a real update path; external sync tasks below are never
            // polled, so this widget regression does not perform file or IPC work.
            let previous_result = if mode == "error" {
                Err("Cannot read the previous file".into())
            } else {
                Ok(previous.clone())
            };
            drop(update(&mut state, Message::Synced(previous_result)));
            if mode == "none" {
                drop(update(
                    &mut state,
                    Message::Loaded(Ok(previous.loaded.clone())),
                ));
            }
            drop(update(&mut state, Message::Select(target.id.clone())));
            let stored_notice = state.notice.clone();
            let mut cache = Cache::default();
            let idle = rendered_text(&state, &mut cache, &mut renderer);
            if let Some(notice) = &stored_notice {
                assert!(idle.contains(notice));
            }
            assert!(!idle.iter().any(|text| text.starts_with("Previous status:")));

            drop(update(&mut state, Message::Sync(target.id.clone())));
            assert!(state.busy && state.syncing && !state.discovering);
            assert_eq!(state.notice, stored_notice);
            let active = rendered_text(&state, &mut cache, &mut renderer);
            assert!(active.iter().any(|text| text == "Syncing…"));
            if let Some(notice) = &stored_notice {
                assert!(active.contains(&format!("Previous status: {notice}")));
                assert!(!active.contains(notice), "an old result must be historical");
            } else {
                assert!(
                    !active
                        .iter()
                        .any(|text| text.starts_with("Previous status:"))
                );
                assert!(
                    !active
                        .iter()
                        .any(|text| text == "No changes needed on this device")
                );
            }
            if mode == "preserved" {
                assert!(active.iter().any(|text| {
                    text.starts_with("1 prior copy recorded for review.")
                        && text.contains(".centeralsync-preserved-*")
                }));
            }

            drop(update(&mut state, Message::Select(first.id.clone())));
            assert_eq!(state.notice, stored_notice);
            assert_eq!(
                state.single_sync_target.as_ref(),
                Some(&("account-a".to_owned(), target.id.clone()))
            );
            let navigated = rendered_text(&state, &mut cache, &mut renderer);
            assert!(navigated.iter().any(|text| text == "Sync"));
            assert!(!navigated.iter().any(|text| text == "Syncing…"));
            if let Some(notice) = &stored_notice {
                assert!(navigated.contains(&format!("Previous status: {notice}")));
                assert!(!navigated.contains(notice));
            }

            let mut completed = previous;
            completed.report = SyncReport::default();
            let completion = if mode == "error" {
                Err("The current file could not be read".into())
            } else {
                Ok(completed)
            };
            drop(update(&mut state, Message::Synced(completion)));
            assert!(!state.busy && !state.syncing);
            assert_eq!(state.selected.as_deref(), Some(first.id.as_str()));
            let expected = if mode == "error" {
                "Target (target-folder): The current file could not be read"
            } else {
                "Target (target-folder): No changes needed on this device"
            };
            assert_eq!(state.notice.as_deref(), Some(expected));
            let settled = rendered_text(&state, &mut cache, &mut renderer);
            assert!(settled.iter().any(|text| text == expected));
            assert!(
                !settled
                    .iter()
                    .any(|text| text.starts_with("Previous status:"))
            );
            assert!(!settled.iter().any(|text| text == "Syncing…"));
        }

        // Loading/retrying an empty view keeps the current discovery error;
        // it must not acquire a historical sync label or invent a success.
        let (mut state, task) = boot();
        drop(task);
        let mut cache = Cache::default();
        let loading = rendered_text(&state, &mut cache, &mut renderer);
        assert!(loading.iter().any(|text| text == "Checking Centeral…"));
        drop(update(
            &mut state,
            Message::Loaded(Err("Cannot load saved folders".into())),
        ));
        for retrying in [false, true] {
            if retrying {
                drop(update(&mut state, Message::Refresh));
            }
            let empty = rendered_text(&state, &mut cache, &mut renderer);
            assert!(empty.iter().any(|text| text == "Cannot load saved folders"));
            assert!(
                !empty
                    .iter()
                    .any(|text| text.starts_with("Previous status:"))
            );
            assert!(
                !empty
                    .iter()
                    .any(|text| text == "No changes needed on this device")
            );
        }
    }

    #[test]
    fn single_folder_feedback_keeps_its_target_across_navigation_and_recovery() {
        for mode in [
            "unchanged",
            "changed",
            "preserved",
            "sync-error",
            "local-error",
            "offline",
        ] {
            let (mut state, _) = boot();
            let first = saved_space("first", "Work", "alias-root");
            let target = saved_space("target", "Work", "healthy/not running");
            let label = format!("{} ({})", target.name, target.local_root.display());
            let mut outcome = existing_space_outcome();
            outcome.loaded.sets = vec![first.clone(), target.clone()];
            let _ = update(&mut state, Message::Loaded(Ok(outcome.loaded.clone())));
            state.notice = Some("alias-root: resolve the duplicate attachment".into());
            let _ = update(&mut state, Message::Select(target.id.clone()));
            let _ = update(&mut state, Message::Sync(target.id.clone()));
            assert_eq!(state.operation_label.as_deref(), Some(label.as_str()));
            assert_eq!(
                state.single_sync_target.as_ref(),
                Some(&("account-a".to_owned(), target.id.clone()))
            );
            assert_eq!(sync_action_label(&state, &target), "Syncing…");
            assert_eq!(sync_action_label(&state, &first), "Sync");
            let _ = update(&mut state, Message::Select(first.id.clone()));
            assert_eq!(state.selected.as_deref(), Some(first.id.as_str()));
            assert_eq!(sync_action_label(&state, &first), "Sync");
            let _ = update(&mut state, Message::Select(target.id.clone()));
            assert_eq!(sync_action_label(&state, &target), "Syncing…");
            let _ = update(&mut state, Message::Select(first.id.clone()));
            // A refresh cannot steal the result label while this sync owns busy.
            let _ = update(&mut state, Message::Refresh);
            assert!(state.busy && state.syncing);
            assert_eq!(state.operation_label.as_deref(), Some(label.as_str()));
            let (result, expected) = match mode {
                "changed" => {
                    outcome.report.uploaded = 2;
                    (Ok(outcome), "Synced 2 changes")
                }
                "preserved" => {
                    outcome.report.preserved_local.push("old.txt".into());
                    (
                        Ok(outcome),
                        "No changes needed on this device · kept 1 prior copy for review. Open folder and show hidden files: old.txt",
                    )
                }
                "sync-error" => {
                    outcome.error = Some("resolve the duplicate attachment before retrying".into());
                    (
                        Ok(outcome),
                        "resolve the duplicate attachment before retrying",
                    )
                }
                "local-error" => (
                    Err("local ownership failure".into()),
                    "local ownership failure",
                ),
                "offline" => (
                    Err("Centeral is not running".into()),
                    "Centeral is not running",
                ),
                _ => (Ok(outcome), "No changes needed on this device"),
            };
            let _ = update(&mut state, Message::Synced(result));
            assert_eq!(state.selected.as_deref(), Some(first.id.as_str()));
            assert_eq!(
                state.notice.as_deref(),
                Some(format!("{label}: {expected}").as_str())
            );
            assert!(!state.busy && !state.syncing);
            assert!(state.operation_label.is_none());
            assert!(state.single_sync_target.is_none());
            assert_eq!(sync_action_label(&state, &first), "Sync");
            assert_eq!(sync_action_label(&state, &target), "Sync");
            // The target path contains "not running", but only the raw error can
            // downgrade connectivity; a label must never be interpreted as one.
            assert_eq!(state.online, mode != "offline");
            let _ = update(&mut state, Message::Select(target.id.clone()));
            assert_eq!(
                state.notice.as_deref(),
                Some(format!("{label}: {expected}").as_str())
            );

            let _ = update(&mut state, Message::SyncAll);
            assert!(state.operation_label.is_none());
            assert!(state.single_sync_target.is_none());
            assert_eq!(sync_action_label(&state, &first), "Syncing…");
            assert_eq!(sync_action_label(&state, &target), "Syncing…");
            let mut aggregate = existing_space_outcome();
            aggregate.loaded.sets = vec![first, target];
            aggregate.error = Some("Work (alias-root): resolve the duplicate attachment".into());
            let _ = update(&mut state, Message::Synced(Ok(aggregate)));
            assert_eq!(
                state.notice.as_deref(),
                Some("Work (alias-root): resolve the duplicate attachment")
            );
            assert!(!state.busy && !state.syncing);
        }

        for attaching in [false, true] {
            let (mut state, _) = boot();
            let _ = update(
                &mut state,
                Message::Loaded(Ok(existing_space_outcome().loaded)),
            );
            if attaching {
                let _ = update(
                    &mut state,
                    Message::Attach(AvailableSet {
                        can_write: None,
                        account_id: "account-a".into(),
                        id: "shared".into(),
                        name: "Chosen".into(),
                    }),
                );
                let _ = update(&mut state, Message::ChooseFolder);
            } else {
                let _ = update(&mut state, Message::Add);
                let _ = update(&mut state, Message::DraftName("Chosen".into()));
                let _ = update(&mut state, Message::ChooseFolder);
            }
            let generation = state.form_generation;
            let _ = update(
                &mut state,
                Message::FolderChosen(generation, Some("chosen-folder".into())),
            );
            let label = "Chosen (chosen-folder)";
            assert_eq!(state.operation_label.as_deref(), Some(label));
            let _ = update(
                &mut state,
                Message::Configured(generation.wrapping_sub(1), Err("stale".into())),
            );
            let _ = update(&mut state, Message::Synced(Ok(existing_space_outcome())));
            assert!(state.busy);
            assert_eq!(state.operation_label.as_deref(), Some(label));
            let _ = update(
                &mut state,
                Message::Configured(generation, Err("cannot save attachment".into())),
            );
            assert!(!state.busy);
            assert!(state.operation_label.is_none());
            assert_eq!(state.form_error.as_deref(), Some("cannot save attachment"));
            assert_eq!(state.notice, state.form_error);
            let _ = update(&mut state, Message::ChooseFolder);
            let retry = state.form_generation;
            let _ = update(
                &mut state,
                Message::FolderChosen(retry, Some("retry-folder".into())),
            );
            let _ = update(
                &mut state,
                Message::Configured(retry, Ok(existing_space_outcome())),
            );
            assert_eq!(
                state.notice.as_deref(),
                Some("Chosen (retry-folder): No changes needed on this device")
            );
            assert!(state.operation_label.is_none());
            assert!(!state.busy && !state.creating);
        }
    }

    #[test]
    fn remove_worker_rejects_a_same_id_reattachment_and_keeps_its_files() {
        use std::fs;

        let owned = owned_directory("reviewed-remove");
        let root = owned.0.canonicalize().unwrap();
        let config = root.join("config");
        let original = root.join("original");
        let replacement = root.join("replacement");
        let mut worker = SyncEngine::open(config.clone()).unwrap();
        let reviewed = worker.add_set("Work", original.clone(), vec![]).unwrap();
        fs::write(original.join("keep.txt"), b"original bytes").unwrap();

        let mut writer = SyncEngine::open(config.clone()).unwrap();
        writer.remove_set(&reviewed.id).unwrap();
        let current = writer
            .attach_set(&reviewed.id, "Work", replacement.clone(), vec![])
            .unwrap();
        fs::write(replacement.join("keep.txt"), b"replacement bytes").unwrap();
        let survivor = writer.add_set("Other", root.join("other"), vec![]).unwrap();
        drop(writer);

        let config_file = config.join("config.json");
        let before = fs::read(&config_file).unwrap();
        let error = remove_reviewed_set(&mut worker, &reviewed).unwrap_err();
        assert!(error.contains("attachment changed"), "{error}");
        assert_eq!(fs::read(&config_file).unwrap(), before);
        assert_eq!(
            SyncEngine::open(config.clone()).unwrap().sets(),
            &[current.clone(), survivor.clone()]
        );
        assert_eq!(
            fs::read(original.join("keep.txt")).unwrap(),
            b"original bytes"
        );
        assert_eq!(
            fs::read(replacement.join("keep.txt")).unwrap(),
            b"replacement bytes"
        );

        let saved = remove_reviewed_set(&mut worker, &current).unwrap();
        assert_eq!(saved, [survivor]);
        assert_eq!(SyncEngine::open(config).unwrap().sets(), saved.as_slice());
        assert_eq!(
            fs::read(replacement.join("keep.txt")).unwrap(),
            b"replacement bytes"
        );
    }

    #[test]
    fn committed_removal_survives_local_reload_failure() {
        // Model core Ok followed by local reload Err. Tasks are constructed,
        // never polled; no filesystem removal or failure is injected.
        for keep_other in [false, true] {
            let target = saved_space("removed", "Removed", "removed-folder");
            let mut other = saved_space("other", "Other", "other-folder");
            other.preserved_copies = vec!["other-folder/.kept-original.txt".into()];
            let saved_sets = if keep_other {
                vec![other.clone()]
            } else {
                Vec::new()
            };
            let (mut state, _) = boot();
            let mut loaded = existing_space_outcome().loaded;
            loaded.sets = vec![target.clone()];
            loaded.sets.extend(saved_sets.clone());
            let _ = update(&mut state, Message::Loaded(Ok(loaded)));
            let _ = update(&mut state, Message::Select(target.id.clone()));
            let _ = update(&mut state, Message::Remove(target.clone()));
            assert!(state.busy);

            let (loaded, error) = loaded_after_reload(
                saved_sets.clone(),
                Err("local configuration reload failed".into()),
                "Folder removed from this device, but saved folders could not be reloaded",
            );
            assert!(error.is_some());
            let _ = update(&mut state, Message::Removed(Ok(loaded)));
            assert!(!state.busy && !state.syncing);
            assert_eq!(state.sets, saved_sets);
            assert!(!state.sets.iter().any(|set| set.id == target.id));
            assert_eq!(
                state.selected.as_deref(),
                keep_other.then_some(other.id.as_str())
            );
            assert!(state.account_id.is_none() && !state.online);
            assert!(state.groups.is_empty() && state.available.is_empty());
            assert!(!has_sync_targets(&state));
            let notice = state.notice.as_deref().unwrap();
            assert!(notice.contains("Folder removed from this device"));
            assert!(notice.contains("local configuration reload failed"));
            assert!(notice.contains("Refresh to reload before syncing"));
            if keep_other {
                assert_eq!(state.sets[0].local_root, other.local_root);
                assert_eq!(state.sets[0].preserved_copies, other.preserved_copies);
            }

            let refresh = update(&mut state, Message::Refresh);
            assert!(iced_runtime::task::into_stream(refresh).is_some());
            assert!(state.busy && state.account_id.is_none());
            let _ = update(
                &mut state,
                Message::Loaded(Ok(Loaded {
                    pending: Ok(Vec::new()),
                    account_id: Some("account-a".into()),
                    sets: saved_sets,
                    groups: Vec::new(),
                    available: Vec::new(),
                    online: true,
                    error: None,
                })),
            );
            assert!(!state.busy && state.online);
            assert!(!state.sets.iter().any(|set| set.id == target.id));
            assert_eq!(has_sync_targets(&state), keep_other);
            assert!(state.notice.is_none());
        }
    }

    #[test]
    fn removal_and_folder_open_failures_keep_their_initiating_target() {
        let (mut state, _) = boot();
        let healthy = saved_space("healthy", "Work", "healthy");
        let target = saved_space("target", "Work", "shared/not running");
        let conflicting = saved_space("conflicting", "Duplicate", "shared/not running");
        let label = format!("{} ({})", target.name, target.local_root.display());
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets = vec![healthy.clone(), target.clone(), conflicting];
        let _ = update(&mut state, Message::Loaded(Ok(loaded.clone())));
        let _ = update(&mut state, Message::Select(target.id.clone()));
        let _ = update(&mut state, Message::Remove(target.clone()));
        assert!(state.busy);
        assert_eq!(state.selected.as_deref(), Some(target.id.as_str()));
        let _ = update(&mut state, Message::Refresh);
        assert_eq!(state.operation_label.as_deref(), Some(label.as_str()));
        let error = "this folder is already attached to another sync space; resolve the duplicate attachment before retrying";
        let _ = update(&mut state, Message::Removed(Err(error.into())));
        assert_eq!(state.selected.as_deref(), Some(target.id.as_str()));
        assert_eq!(
            state.action_error.as_deref(),
            Some(format!("{label}: {error}. Refresh to reload before syncing.").as_str())
        );
        assert_eq!(state.sets, loaded.sets);
        assert!(!state.busy && !state.syncing);
        assert!(state.operation_label.is_none());
        assert!(!state.online && state.account_id.is_none());
        assert!(state.groups.is_empty() && state.available.is_empty());
        let removal_error = state.action_error.clone();
        drop(update(&mut state, Message::Tick));
        assert!(state.busy && state.syncing);
        let mut discovered = loaded.clone();
        discovered.error = Some("Background discovery status".into());
        drop(complete_background_discovery(
            &mut state,
            Ok(discovered),
            Instant::now(),
        ));
        assert_eq!(state.action_error, removal_error);
        assert_eq!(state.notice.as_deref(), Some("Background discovery status"));
        let _ = update(&mut state, Message::Select(healthy.id.clone()));
        assert_eq!(
            state.action_error.as_deref(),
            Some(format!("{label}: {error}. Refresh to reload before syncing.").as_str())
        );
        // Explicit navigation during a second attempt must not retarget failure.
        let _ = update(&mut state, Message::Select(target.id.clone()));
        let _ = update(&mut state, Message::Remove(target.clone()));
        let _ = update(&mut state, Message::Select(healthy.id.clone()));
        let _ = update(&mut state, Message::Removed(Err(error.into())));
        assert_eq!(state.selected.as_deref(), Some(healthy.id.as_str()));
        assert_eq!(
            state.action_error.as_deref(),
            Some(format!("{label}: {error}. Refresh to reload before syncing.").as_str())
        );
        assert_eq!(state.sets, loaded.sets);
        assert!(!state.busy && !state.online && state.account_id.is_none());
        assert!(state.groups.is_empty() && state.available.is_empty());

        // Only acknowledgement clears the historical failure; successful
        // removal retains ordinary reload/selection behavior.
        let expected = state.action_error.clone().unwrap();
        let generation = state.action_error_generation;
        drop(update(
            &mut state,
            Message::DismissActionError(expected, generation),
        ));
        assert!(state.action_error.is_none());
        let _ = update(&mut state, Message::Select(target.id.clone()));
        let _ = update(&mut state, Message::Remove(target.clone()));
        loaded.sets.retain(|set| set.id != target.id);
        let _ = update(&mut state, Message::Removed(Ok(loaded.clone())));
        assert_eq!(state.selected.as_deref(), Some(healthy.id.as_str()));
        assert_eq!(state.sets, loaded.sets);
        assert!(state.notice.is_none() && state.operation_label.is_none());
        assert!(!state.busy && state.online);

        // Folder open requests are independent: a late local failure must carry
        // its own path without consuming an ongoing sync's result label.
        let opened: PathBuf = "earlier/not running".into();
        let _ = update(&mut state, Message::OpenFolder(opened.clone()));
        let _ = update(&mut state, Message::OpenFolder(healthy.local_root.clone()));
        let _ = update(
            &mut state,
            Message::FolderOpened(healthy.local_root.clone(), Ok(())),
        );
        let _ = update(&mut state, Message::Sync(healthy.id.clone()));
        let sync_label = state.operation_label.clone();
        let _ = update(
            &mut state,
            Message::FolderOpened(opened.clone(), Err("Folder opener returned failure".into())),
        );
        assert_eq!(
            state.action_error.as_deref(),
            Some("earlier/not running: Folder opener returned failure")
        );
        assert_eq!(state.operation_label, sync_label);
        assert!(state.busy && state.syncing && state.online);
        let mut outcome = existing_space_outcome();
        outcome.loaded = loaded.clone();
        let _ = update(&mut state, Message::Synced(Ok(outcome)));
        assert_eq!(
            state.notice.as_deref(),
            Some("Work (healthy): No changes needed on this device")
        );
        let opening_error = state.action_error.clone();
        assert_eq!(
            opening_error.as_deref(),
            Some("earlier/not running: Folder opener returned failure")
        );
        drop(update(&mut state, Message::Tick));
        assert!(state.busy && state.syncing);
        let mut background = existing_space_outcome();
        background.loaded = loaded.clone();
        drop(update(&mut state, Message::Synced(Ok(background))));
        assert_eq!(
            state.notice.as_deref(),
            Some("No changes needed on this device")
        );
        assert_eq!(state.action_error, opening_error);
        drop(update(
            &mut state,
            Message::FolderOpened(healthy.local_root.clone(), Ok(())),
        ));
        assert_eq!(state.action_error, opening_error);

        // A pending folder opener also cannot own a picker cancellation or a
        // later form save. Existing stale-generation checks remain in force.
        let _ = update(&mut state, Message::OpenFolder(opened.clone()));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("Draft".into()));
        let _ = update(&mut state, Message::ChooseFolder);
        let cancelled = state.form_generation;
        let _ = update(&mut state, Message::FolderChosen(cancelled, None));
        assert!(state.creating && !state.busy && state.form_operation.is_none());
        let _ = update(&mut state, Message::ChooseFolder);
        let generation = state.form_generation;
        let _ = update(
            &mut state,
            Message::FolderChosen(generation, Some("chosen".into())),
        );
        let form_owner = state.form_operation;
        let form_label = state.operation_label.clone();
        let _ = update(
            &mut state,
            Message::FolderOpened(opened, Err("No such file or directory".into())),
        );
        assert_eq!(
            state.action_error.as_deref(),
            Some("earlier/not running: No such file or directory")
        );
        assert_eq!(state.form_operation, form_owner);
        assert_eq!(state.operation_label, form_label);
        assert!(state.busy && state.creating && state.online);
        assert!(state.form_error.is_none());
        let _ = update(
            &mut state,
            Message::Configured(cancelled, Err("stale".into())),
        );
        assert_eq!(state.operation_label, form_label);
        let _ = update(
            &mut state,
            Message::Configured(generation, Err("cannot save".into())),
        );
        assert_eq!(state.form_error.as_deref(), Some("cannot save"));
        assert_eq!(state.notice, state.form_error);
        assert!(!state.busy && state.operation_label.is_none());
        let notice = state.notice.clone();
        let action_error = state.action_error.clone();
        let _ = update(
            &mut state,
            Message::FolderOpened(healthy.local_root, Ok(())),
        );
        assert_eq!(state.notice, notice);
        assert_eq!(state.action_error, action_error);
        assert!(state.online);
    }

    #[test]
    fn chooser_retry_keeps_captured_account_groups_and_folder_after_turnover() {
        for attaching in [false, true] {
            let mut state = editing_space(attaching);
            let captured_group = GroupRecord {
                id: "original-group".into(),
                name: "Original group".into(),
                members: vec![],
                resources: vec![],
                created_at: 0,
            };
            state.draft_available_groups = vec![captured_group.clone()];
            let _ = update(&mut state, Message::ChooseFolder);
            let generation = state.form_generation;
            let mut changed = existing_space_outcome().loaded;
            changed.account_id = Some("account-b".into());
            changed.groups = vec![];
            apply_loaded(&mut state, changed);
            let chosen = PathBuf::from("chosen Ω/folder");
            let _ = update(
                &mut state,
                Message::FolderChosen(generation, Some(chosen.clone())),
            );
            assert_eq!(state.draft_account_id.as_deref(), Some("account-a"));
            assert_eq!(state.draft_available_groups, vec![captured_group]);
            assert_eq!(state.draft_path.as_ref(), Some(&chosen));
            if attaching {
                assert_eq!(
                    state.pending_attach.as_ref().unwrap().account_id,
                    "account-a"
                );
            }
            let _ = update(
                &mut state,
                Message::Configured(generation, Err("account changed before saving".into())),
            );
            assert!(state.creating && !state.busy);
            assert_eq!(state.draft_name, "unsaved Ω");
            assert!(state.draft_groups.contains("group"));
            assert!(
                state
                    .form_error
                    .as_deref()
                    .unwrap()
                    .contains("account changed")
            );
            let _ = update(&mut state, Message::RetrySave);
            let retry = state.form_generation;
            assert_ne!(retry, generation);
            assert_eq!(state.form_operation, Some(FormOperation::Saving(retry)));
            assert_eq!(state.draft_account_id.as_deref(), Some("account-a"));
            assert_eq!(state.draft_path.as_ref(), Some(&chosen));
            let _ = update(
                &mut state,
                Message::Configured(generation, Ok(existing_space_outcome())),
            );
            assert_eq!(state.form_operation, Some(FormOperation::Saving(retry)));
            let _ = update(
                &mut state,
                Message::Configured(retry, Err("still the wrong account".into())),
            );
            let _ = update(&mut state, Message::CancelAdd);
            assert!(!state.creating && !state.busy);
        }
    }

    #[test]
    fn offline_draft_and_stale_available_choice_never_adopt_a_later_account() {
        let (mut state, _) = boot();
        state.busy = false;
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("Offline draft".into()));
        let _ = update(&mut state, Message::Tick);
        assert!(
            !state.busy && !state.syncing,
            "an empty draft defers automatic discovery"
        );
        // An explicit refresh remains available and must not recapture the draft account.
        let _ = update(&mut state, Message::Refresh);
        assert!(state.busy && state.discovering && !state.syncing);
        let _ = update(
            &mut state,
            Message::Loaded(Ok(existing_space_outcome().loaded)),
        );
        assert_eq!(state.account_id.as_deref(), Some("account-a"));
        assert!(state.draft_account_id.is_none());
        assert_eq!(state.draft_name, "Offline draft");
        assert!(!state.busy && state.creating);
        let _ = update(&mut state, Message::ChooseFolder);
        let generation = state.form_generation;
        let _ = update(
            &mut state,
            Message::FolderChosen(generation, Some("offline-folder".into())),
        );
        assert!(state.draft_account_id.is_none());
        let _ = update(
            &mut state,
            Message::Configured(generation, Err("local folder invalid".into())),
        );
        let _ = update(&mut state, Message::CancelAdd);
        state.account_id = Some("account-b".into());
        let before = state.form_generation;
        let _ = update(
            &mut state,
            Message::Attach(AvailableSet {
                can_write: None,
                account_id: "account-a".into(),
                id: "shared".into(),
                name: "Shared".into(),
            }),
        );
        assert_eq!(state.form_generation, before);
        assert!(!state.busy && !state.creating);
        assert!(state.notice.as_deref().unwrap().contains("account changed"));
    }

    #[test]
    fn sync_selection_skips_other_accounts_and_reports_the_unsynced_folders() {
        let owned = saved_space("owned", "Work", "owned-folder");
        let mut foreign = saved_space("foreign", "Work", "foreign-folder");
        foreign.account_id = Some("account-b".into());
        let mut legacy = saved_space("legacy", "Legacy", "legacy-folder");
        legacy.account_id = None;
        let sets = vec![owned.clone(), foreign.clone(), legacy.clone()];
        assert_eq!(
            sync_targets(&sets, Some("account-a")),
            vec![("owned".into(), "Work (owned-folder)".into())]
        );
        assert!(sync_targets(&sets, None).is_empty());
        let skipped = skipped_account_notice(&sets, Some("account-a")).unwrap();
        assert!(skipped.contains("Work (foreign-folder), account account-b"));
        assert!(skipped.contains("Legacy (legacy-folder), account not confirmed"));
        assert!(!skipped.contains("owned-folder"));
        let (mut mixed, _) = boot();
        mixed.busy = true;
        mixed.syncing = true;
        mixed.account_id = Some("account-a".into());
        mixed.sets = sets;
        assert_eq!(sync_action_label(&mixed, &mixed.sets[0]), "Syncing…");
        assert_eq!(sync_action_label(&mixed, &mixed.sets[1]), "Sync paused");
        assert_eq!(sync_action_label(&mixed, &mixed.sets[2]), "Sync paused");
        assert!(skipped_account_notice(&[owned], Some("account-a")).is_none());
        let (mut state, _) = boot();
        state.busy = false;
        state.account_id = Some("account-a".into());
        state.sets = vec![foreign.clone(), legacy];
        let _ = update(&mut state, Message::Sync(foreign.id));
        assert!(!state.busy && !state.syncing);
        let _ = update(&mut state, Message::Tick);
        assert!(state.busy && state.syncing);
        assert_eq!(
            sync_action_label(&state, &state.sets[0]),
            "Checking Centeral…"
        );
        let mut refreshed = existing_space_outcome().loaded;
        refreshed.account_id = Some("account-b".into());
        refreshed.sets = state.sets.clone();
        let _ = complete_background_discovery(&mut state, Ok(refreshed), Instant::now());
        assert_eq!(state.account_id.as_deref(), Some("account-b"));
        assert!(!state.busy && !state.syncing);
        assert_eq!(state.sets[0].account_id.as_deref(), Some("account-b"));
        assert!(state.sets[1].account_id.is_none());
        let _ = update(&mut state, Message::Tick);
        assert_eq!(sync_action_label(&state, &state.sets[0]), "Syncing…");
    }

    #[test]
    fn committed_account_confirmation_survives_local_reload_failure() {
        // The saved row models core Ok. No Provider or persistence operation is
        // polled; only the reload outcome and actual completion handler run.
        let (mut state, _) = boot();
        let mut original = saved_space("confirm", "Confirm", "confirmed-folder");
        original.account_id = None;
        original.preserved_copies = vec!["confirmed-folder/.kept-original.txt".into()];
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets = vec![original.clone()];
        let _ = update(&mut state, Message::Loaded(Ok(loaded)));
        let review = AccountConfirmation {
            set: original.clone(),
            account_id: "account-a".into(),
        };
        let _ = update(&mut state, Message::ReviewAccount(review.clone()));
        let _ = update(&mut state, Message::ConfirmAccount(review));
        let generation = state.confirming_account.unwrap();
        let mut confirmed = original.clone();
        confirmed.account_id = Some("account-a".into());
        let (loaded, error) = loaded_after_reload(
            vec![confirmed.clone()],
            Err("local configuration reload failed".into()),
            "Saved folders could not be reloaded after account confirmation",
        );
        assert!(error.is_some());
        let _ = update(
            &mut state,
            Message::AccountConfirmed(generation, Ok(loaded)),
        );
        assert!(!state.busy && state.confirming_account.is_none());
        assert!(state.account_review.is_none());
        assert_eq!(state.sets, vec![confirmed.clone()]);
        assert_eq!(state.sets[0].local_root, original.local_root);
        assert_eq!(state.sets[0].preserved_copies, original.preserved_copies);
        assert!(state.account_id.is_none() && !state.online);
        assert!(state.groups.is_empty() && state.available.is_empty());
        assert!(!can_sync(&state.sets[0], state.account_id.as_deref()));
        let notice = state.notice.clone();
        assert!(notice.as_deref().unwrap().contains("Account confirmed"));
        assert!(
            notice
                .as_deref()
                .unwrap()
                .contains("local configuration reload failed")
        );
        assert!(
            notice
                .as_deref()
                .unwrap()
                .contains("Refresh to reload before syncing")
        );
        let _ = update(
            &mut state,
            Message::AccountConfirmed(generation, Err("late result".into())),
        );
        assert_eq!(state.notice, notice);

        let refresh = update(&mut state, Message::Refresh);
        assert!(iced_runtime::task::into_stream(refresh).is_some());
        assert!(state.busy && state.account_id.is_none());
        let _ = update(
            &mut state,
            Message::Loaded(Ok(Loaded {
                pending: Ok(Vec::new()),
                account_id: Some("account-b".into()),
                sets: vec![confirmed],
                groups: Vec::new(),
                available: Vec::new(),
                online: true,
                error: None,
            })),
        );
        assert!(!state.busy && state.online);
        assert_eq!(state.account_id.as_deref(), Some("account-b"));
        assert_eq!(state.sets[0].account_id.as_deref(), Some("account-a"));
        assert!(!can_sync(&state.sets[0], state.account_id.as_deref()));
        assert!(state.notice.is_none());
    }

    #[test]
    fn account_confirmation_rejects_changed_rows_and_keeps_completion_ownership() {
        let (mut state, _) = boot();
        let mut loaded = existing_space_outcome().loaded;
        loaded.sets[0].account_id = None;
        let original = loaded.sets[0].clone();
        let _ = update(&mut state, Message::Loaded(Ok(loaded)));
        let review = AccountConfirmation {
            set: original.clone(),
            account_id: "account-a".into(),
        };
        let _ = update(&mut state, Message::ReviewAccount(review.clone()));
        state.account_id = Some("account-b".into());
        let _ = update(&mut state, Message::ConfirmAccount(review.clone()));
        assert!(!state.busy && state.confirming_account.is_none());
        assert_eq!(state.account_review.as_ref(), Some(&review));
        assert!(state.sets[0].account_id.is_none());
        state.account_id = Some("account-a".into());
        state.sets[0].local_root = "replacement-folder".into();
        let _ = update(&mut state, Message::ConfirmAccount(review.clone()));
        assert!(!state.busy && state.confirming_account.is_none());
        state.sets[0] = original;
        let _ = update(&mut state, Message::ConfirmAccount(review.clone()));
        let generation = state.confirming_account.unwrap();
        for message in [
            Message::CancelAdd,
            Message::Add,
            Message::Select("other".into()),
            Message::Tick,
        ] {
            let _ = update(&mut state, message);
        }
        assert!(state.busy);
        assert_eq!(state.account_review.as_ref(), Some(&review));
        let _ = update(
            &mut state,
            Message::AccountConfirmed(
                generation.wrapping_sub(1),
                Ok(existing_space_outcome().loaded),
            ),
        );
        assert_eq!(state.confirming_account, Some(generation));
        assert!(state.sets[0].account_id.is_none());
        let _ = update(
            &mut state,
            Message::AccountConfirmed(generation, Err("Provider account changed".into())),
        );
        assert!(!state.busy && state.confirming_account.is_none());
        assert_eq!(state.account_review.as_ref(), Some(&review));
        assert!(state.notice.as_deref().unwrap().contains("account changed"));
        assert!(state.account_id.is_none() && !state.online);
        assert!(state.groups.is_empty() && state.available.is_empty());
        assert!(
            state
                .notice
                .as_deref()
                .unwrap()
                .contains("Refresh to reload before syncing")
        );
        let _ = update(&mut state, Message::ConfirmAccount(review.clone()));
        assert!(state.confirming_account.is_none());
        // A real refresh result is required before retrying confirmation.
        let refresh = update(&mut state, Message::Refresh);
        assert!(iced_runtime::task::into_stream(refresh).is_some());
        let mut refreshed = existing_space_outcome().loaded;
        refreshed.sets = state.sets.clone();
        let _ = update(&mut state, Message::Loaded(Ok(refreshed)));
        let _ = update(&mut state, Message::ConfirmAccount(review));
        let retry = state.confirming_account.unwrap();
        assert_ne!(retry, generation);
        let mut confirmed = existing_space_outcome().loaded;
        confirmed.account_id = None;
        confirmed.online = false;
        confirmed.error = Some("Centeral became unavailable during refresh".into());
        let _ = update(&mut state, Message::AccountConfirmed(retry, Ok(confirmed)));
        assert!(state.account_review.is_none());
        assert_eq!(state.sets[0].account_id.as_deref(), Some("account-a"));
        assert!(!state.busy && !state.syncing);
        let notice = state.notice.as_deref().unwrap();
        assert!(notice.contains("Account confirmed"));
        assert!(notice.contains("automatically"));
        assert!(notice.contains("Refresh failed: Centeral became unavailable during refresh"));
        assert!(!state.online && state.account_id.is_none());
    }

    #[test]
    fn retained_account_confirmation_press_cannot_retarget_its_account_or_folder() {
        let mut set = saved_space("legacy", "Legacy", "chosen-folder");
        set.account_id = None;
        let original = AccountConfirmation {
            set,
            account_id: "account-a".into(),
        };
        let mut other_account = original.clone();
        other_account.account_id = "account-b".into();
        let mut other_folder = original.clone();
        other_folder.set.local_root = "other-folder".into();
        for (review, activates) in [
            (original.clone(), true),
            (other_account, false),
            (other_folder, false),
        ] {
            let (focused, messages) = keyboard::tests::probe_replacement_release(
                confirmation_control_id(&original),
                confirmation_control_id(&review),
            );
            assert_eq!(focused, activates);
            assert_eq!(messages, if activates { vec![7] } else { vec![] });
        }
    }

    #[test]
    fn sharing_review_compact_footer_and_keyboard_cancel_remain_reachable() {
        use iced::advanced::widget::Id;
        #[derive(Default)]
        struct TextBounds(Vec<(String, Rectangle)>);
        impl Operation for TextBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.0.push((value.to_owned(), bounds));
            }
        }
        let mut renderer = focus_test_renderer();
        for dark in [false, true] {
            let mut state = sharing::admitted_sharing_fixture_for_test();
            state.width = 520.0;
            state.system_dark = dark;
            drop(update(
                &mut state,
                Message::Sharing(sharing::SharingMessage::Applied(
                    41,
                    Err("The reviewed group changed. Review current sharing again.".into()),
                )),
            ));
            let mut ui = TestUi::build(
                view(&state),
                Size::new(520.0, 480.0),
                Default::default(),
                &mut renderer,
            );
            let mut texts = TextBounds::default();
            ui.operate(&renderer, &mut texts);
            for label in ["Close review", "Share folder with this group"] {
                let bounds: Vec<_> = texts
                    .0
                    .iter()
                    .filter(|(value, _)| value == label)
                    .map(|(_, bounds)| bounds)
                    .collect();
                assert_eq!(bounds.len(), 1, "actual fixed-footer text must exist once");
                let bounds = bounds[0];
                assert!(bounds.width > 0.0 && bounds.height > 0.0);
                assert!(
                    bounds.x >= 0.0
                        && bounds.y >= 0.0
                        && bounds.x + bounds.width <= 520.0
                        && bounds.y + bounds.height <= 480.0,
                    "{label} must fit the measured 520x480 root: {bounds:?}"
                );
            }
            // These witnesses check the review's actual text tree; they do not
            // claim every scrollable field is simultaneously visible.
            assert!(
                texts
                    .0
                    .iter()
                    .any(|(value, _)| value.contains("changing and deleting data"))
            );
            assert!(
                texts
                    .0
                    .iter()
                    .any(|(value, _)| value.contains("unopened-sharing-fixture"))
            );
            for part in ["files", "manifest", "entries"] {
                assert!(
                    texts
                        .0
                        .iter()
                        .any(|(value, _)| value.contains(&format!("/{part}\nPublic key:")))
                );
            }
            apply_focus_task(
                &mut ui,
                &renderer,
                keyboard::focus("sync-sharing-cancel:41"),
            );
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::new("sync-sharing-cancel:41")]
            );
            apply_focus_task(&mut ui, &renderer, keyboard::focus_cycle(None, false));
            assert_eq!(
                focused_ids(&mut ui, &renderer),
                [Id::new("sync-sharing-cancel:41")],
                "failed confirmation is not a live keyboard action"
            );
            let messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(
                messages.as_slice(),
                [Message::Sharing(sharing::SharingMessage::Cancel(41))]
            ));
            drop(ui);
            let focus = update(&mut state, messages.into_iter().next().unwrap());
            assert!(!sharing::active(&state));
            let expected = sharing::control_id(&state.sets[0], &state.sets[0].group_ids[0]);
            let mut browse = TestUi::build(
                view(&state),
                Size::new(520.0, 480.0),
                Default::default(),
                &mut renderer,
            );
            apply_focus_task(&mut browse, &renderer, focus);
            assert_eq!(focused_ids(&mut browse, &renderer), [Id::from(expected)]);
        }
    }
}
