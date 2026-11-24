#[path = "keyboard.rs"]
pub(crate) mod keyboard;
#[path = "semantics.rs"]
mod semantics;

use centeral_sdk::protocol::GroupRecord;
use centeralssh_core::{HostRecord, ServiceConfig, ServiceOwner, SshEngine, validate_service_name};
use futures::{SinkExt, StreamExt};
use iced::advanced::widget::operation::Operation;
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::theme::Palette;
use iced::widget::{
    Sensor, Space, button, checkbox, column, container, row, rule, scrollable, text, text_input,
};
use iced::{
    Border, Color, Element, Length, Rectangle, Shadow, Size, Subscription, Task, Theme, Vector,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

type HostKey = (String, String, String);
type TerminalExit = futures::channel::oneshot::Receiver<Result<(), String>>;

#[derive(Clone, Debug)]
struct TerminalRequest {
    host: HostRecord,
    owner: ServiceOwner,
}

pub struct State {
    hosts: Vec<HostRecord>,
    services: Vec<ServiceConfig>,
    services_known: bool,
    groups: Vec<GroupRecord>,
    selected: Option<HostKey>,
    creating: bool,
    name: String,
    name_error: Option<String>,
    selected_groups: BTreeSet<String>,
    draft_service_id: String,
    current_owner: Option<ServiceOwner>,
    draft_owner: Option<ServiceOwner>,
    account_confirmation: Option<AccountConfirmation>,
    close_requested: Option<iced::window::Id>,
    shutdown_started: bool,
    shutdown_pending: Option<String>,
    shutdown_failed: Option<String>,
    publication_notices: Vec<String>,
    local_state_notice: Option<String>,
    busy: bool,
    refreshing: bool,
    initial_loading: bool,
    terminal_request: u64,
    pending_terminal: Option<(HostKey, ServiceOwner)>,
    online: bool,
    restore_pending: bool,
    error: Option<String>,
    refresh_error: Option<String>,
    notice: Option<String>,
    feedback_scroll: FeedbackScroll,
    feedback_generation: u64,
    dark: bool,
    accent: Color,
    width: f32,
    refresh_accessibility: semantics::RefreshAccessibility,
}

#[cfg(test)]
impl State {
    pub(crate) fn startup_layout_width(&self) -> f32 {
        self.width
    }

    pub(crate) fn startup_waiting_for_load(&self) -> bool {
        self.busy && self.initial_loading
    }

    pub(crate) fn startup_close_state(&self) -> (Option<iced::window::Id>, bool) {
        (self.close_requested, self.shutdown_started)
    }
}

#[derive(Clone, Debug)]
struct AccountConfirmation {
    service: ServiceConfig,
    owner: ServiceOwner,
}

impl AccountConfirmation {
    fn matches(&self, state: &State) -> bool {
        self.service.owner.is_none()
            && state.current_owner.as_ref() == Some(&self.owner)
            && state
                .services
                .iter()
                .any(|service| service == &self.service)
    }
}

#[derive(Clone, Debug)]
pub enum ShutdownCompletion {
    Complete,
    LocalClosed { registration_error: String },
}

#[derive(Clone, Debug)]
pub enum Message {
    Loaded(Result<Loaded, LoadFailure>),
    Home,
    Select(HostKey),
    Add,
    Cancel,
    MoveFocus(bool),
    PageConfirmation(bool),
    ScrollFeedback(u64, bool),
    FeedbackContentResized(Size),
    FeedbackViewportResized(Size),
    FeedbackScrolled(u64, f32),
    Name(String),
    ToggleGroup(String, bool),
    Save,
    Saved(Result<Loaded, LoadFailure>),
    Connect(HostKey, ServiceOwner),
    Connected {
        request: u64,
        result: Result<String, String>,
    },
    TerminalExited {
        request: u64,
        result: Result<(), String>,
    },
    Remove(String),
    Removed(Result<Loaded, LoadFailure>),
    ReviewAccount(String),
    ConfirmAccount,
    AccountConfirmed(Result<Loaded, LoadFailure>),
    WindowCloseRequested(iced::window::Id),
    ShutdownFinished(Result<ShutdownCompletion, String>),
    RetryShutdown,
    CloseLocally,
    ExitWithoutConfirmedCleanup,
    Refresh,
    AccessibilityRefresh(semantics::RefreshRequest),
    Appearance(bool, Color),
    Resized(f32),
}

#[derive(Clone, Debug)]
pub struct Loaded {
    hosts: Vec<HostRecord>,
    services: Vec<ServiceConfig>,
    groups: Vec<GroupRecord>,
    online: bool,
    restored_services: bool,
    retry_local_host: bool,
    owner: Option<ServiceOwner>,
    publication_notices: PublicationNoticeUpdate,
}

#[derive(Clone, Debug, Default)]
enum LocalStateNotice {
    #[default]
    Unobserved,
    Cleared,
    Failed(String),
}

#[derive(Clone, Debug, Default)]
struct PublicationNoticeUpdate {
    report: Option<Vec<String>>,
    local_state: LocalStateNotice,
}

impl PublicationNoticeUpdate {
    fn apply(self, state: &mut State) {
        if let Some(report) = self.report {
            state.publication_notices = report;
        }
        match self.local_state {
            LocalStateNotice::Unobserved => {}
            LocalStateNotice::Cleared => state.local_state_notice = None,
            LocalStateNotice::Failed(notice) => state.local_state_notice = Some(notice),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoadFailure {
    message: String,
    // This snapshot comes from local configuration, independently of remote discovery.
    services: Option<Vec<ServiceConfig>>,
    owner: Option<ServiceOwner>,
    local_host_failure: bool,
    // None means neither publication nor local presence state was observed.
    publication_notices: Option<Box<PublicationNoticeUpdate>>,
}

impl From<String> for LoadFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            services: None,
            owner: None,
            local_host_failure: false,
            publication_notices: None,
        }
    }
}

impl From<&str> for LoadFailure {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl LoadFailure {
    fn with_publication_notices(mut self, notices: PublicationNoticeUpdate) -> Self {
        if notices.report.is_some() || !matches!(notices.local_state, LocalStateNotice::Unobserved)
        {
            self.publication_notices = Some(Box::new(notices));
        }
        self
    }

    fn with_local_host_failure(mut self) -> Self {
        self.local_host_failure = true;
        self
    }

    fn with_owner(mut self, owner: Option<ServiceOwner>) -> Self {
        self.owner = owner;
        self
    }

    fn with_services(mut self, services: &[ServiceConfig]) -> Self {
        self.services.get_or_insert_with(|| services.to_vec());
        self
    }
}

fn keyboard_target(action: Option<&Message>) -> String {
    match action {
        Some(Message::Select(key) | Message::Connect(key, _)) => format!("{key:?}"),
        Some(Message::Remove(id) | Message::ReviewAccount(id)) => id.clone(),
        _ => String::new(),
    }
}

pub fn boot() -> (State, Task<Message>) {
    (
        State {
            hosts: vec![],
            services: vec![],
            services_known: false,
            groups: vec![],
            selected: None,
            creating: false,
            name: String::new(),
            name_error: None,
            selected_groups: BTreeSet::new(),
            draft_service_id: String::new(),
            current_owner: None,
            draft_owner: None,
            account_confirmation: None,
            close_requested: None,
            shutdown_started: false,
            shutdown_pending: None,
            shutdown_failed: None,
            publication_notices: vec![],
            local_state_notice: None,
            busy: true,
            refreshing: false,
            initial_loading: true,
            terminal_request: 0,
            pending_terminal: None,
            online: false,
            restore_pending: true,
            error: None,
            refresh_error: None,
            notice: None,
            feedback_scroll: FeedbackScroll::default(),
            feedback_generation: 0,
            dark: true,
            accent: Theme::Dark.palette().primary,
            width: 1080.0,
            refresh_accessibility: semantics::RefreshAccessibility::new(),
        },
        Task::perform(load(true), Message::Loaded),
    )
}

const FEEDBACK_SCROLL_ID: &str = "ssh-feedback-scroll";
const FEEDBACK_UP_ID: &str = "ssh-feedback-up";
const FEEDBACK_DOWN_ID: &str = "ssh-feedback-down";
const FEEDBACK_CONTROLS_WIDTH: f32 = 160.0;

// Keep semantic keyboard focus while a newer failure cancels an older pointer press.
fn feedback_occurrence<'a>(
    generation: u64,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(FeedbackOccurrence {
        generation,
        content: content.into(),
    })
}

struct FeedbackOccurrence<'a> {
    generation: u64,
    content: Element<'a, Message>,
}

struct FeedbackOccurrenceState(u64);

impl Widget<Message, Theme, iced::Renderer> for FeedbackOccurrence<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FeedbackOccurrenceState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(FeedbackOccurrenceState(self.generation))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<FeedbackOccurrenceState>();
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

#[derive(Default)]
struct FeedbackScroll {
    content_height: f32,
    viewport_height: f32,
    y: f32,
}

impl FeedbackScroll {
    fn can_scroll(&self, down: bool) -> bool {
        let extent = (self.content_height - self.viewport_height).max(0.0);
        let y = self.y.clamp(0.0, extent);
        if down { y < extent } else { y > 0.0 }
    }
}

fn has_feedback(state: &State) -> bool {
    state.close_requested.is_none()
        && ((!state.online && !state.busy)
            || state.error.is_some()
            || state.refresh_error.is_some()
            || !state.publication_notices.is_empty()
            || state.local_state_notice.is_some()
            || state.notice.is_some())
}

fn feedback_identity(state: &State) -> (bool, Vec<String>) {
    let messages = if state.close_requested.is_some() {
        vec!["Closing shells and finishing owned work…".into()]
    } else if state.error.is_some()
        || state.refresh_error.is_some()
        || !state.publication_notices.is_empty()
        || state.local_state_notice.is_some()
    {
        state
            .error
            .iter()
            .chain(state.refresh_error.iter())
            .chain(state.publication_notices.iter())
            .chain(state.local_state_notice.iter())
            .cloned()
            .collect()
    } else {
        state.notice.iter().cloned().collect()
    };
    // A routine refresh only hides the offline hint while busy. Do not reset
    // someone reading an unchanged failure on each background poll.
    (!state.online, messages)
}

pub fn update_with_feedback(state: &mut State, message: Message) -> Task<Message> {
    let previous = feedback_identity(state);
    let task = update(state, message);
    if previous == feedback_identity(state) {
        return task;
    }
    state.feedback_generation = state.feedback_generation.wrapping_add(1);
    // Equal-size replacement need not emit another Sensor resize notification.
    state.feedback_scroll.y = 0.0;
    Task::batch([
        task,
        iced::advanced::widget::operate(iced::advanced::widget::operation::scrollable::scroll_to(
            iced::advanced::widget::Id::new(FEEDBACK_SCROLL_ID),
            iced::advanced::widget::operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(0.0),
            },
        )),
    ])
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    update_with_connect(state, message, connect)
}

fn update_with_connect(
    state: &mut State,
    message: Message,
    open_terminal: impl FnOnce(TerminalRequest, u64) -> Task<Message>,
) -> Task<Message> {
    update_with_effects(state, message, open_terminal, || {
        Task::perform(shutdown(), Message::ShutdownFinished)
    })
}

fn update_with_effects(
    state: &mut State,
    message: Message,
    open_terminal: impl FnOnce(TerminalRequest, u64) -> Task<Message>,
    stop: impl FnOnce() -> Task<Message>,
) -> Task<Message> {
    let before = refresh_accessibility_context(state);
    let task = update_with_effects_inner(state, message, open_terminal, stop);
    if before != refresh_accessibility_context(state) {
        state.refresh_accessibility.invalidate();
    }
    task
}

// The header remains visible during Create and account confirmation. Only the
// cleanup replacement screens hide it; normal close/busy states disable it.
// The owner value is compared locally and is never exported to native semantics.
fn refresh_accessibility_context(state: &State) -> (bool, bool, bool, Option<ServiceOwner>) {
    (
        state.shutdown_failed.is_none() && state.shutdown_pending.is_none(),
        !state.busy && state.close_requested.is_none(),
        state.shutdown_started,
        state.current_owner.clone(),
    )
}

fn update_with_effects_inner(
    state: &mut State,
    message: Message,
    open_terminal: impl FnOnce(TerminalRequest, u64) -> Task<Message>,
    stop: impl FnOnce() -> Task<Message>,
) -> Task<Message> {
    if let Message::ShutdownFinished(result) = message {
        if !state.shutdown_started {
            return Task::none();
        }
        match result {
            Ok(ShutdownCompletion::Complete) => {
                return state
                    .close_requested
                    .map_or_else(Task::none, iced::window::close);
            }
            Ok(ShutdownCompletion::LocalClosed { registration_error }) => {
                // This state is reached only after local listener/process cleanup joined.
                // Keep every other action closed while the user chooses retry or exit.
                state.shutdown_started = false;
                state.shutdown_pending = Some(registration_error);
                state.busy = true;
                state.notice = None;
                return Task::none();
            }
            Err(error) => {
                #[cfg(target_os = "macos")]
                let close_was_pending = state.close_requested.is_some();
                state.shutdown_started = false;
                state.shutdown_failed = Some(error);
                state.busy = true;
                state.notice = None;
                state.error = None;
                #[cfg(target_os = "macos")]
                if close_was_pending {
                    // Refuse native Quit until the user explicitly accepts unconfirmed cleanup.
                    let _ = winit::platform::macos::cancel_pending_termination();
                }
                return Task::none();
            }
        }
    }
    if state.shutdown_failed.is_some() {
        return match message {
            Message::ExitWithoutConfirmedCleanup => state
                .close_requested
                .map_or_else(Task::none, iced::window::close),
            Message::WindowCloseRequested(_) => {
                // A repeated close cannot retry a terminal host cleanup failure.
                #[cfg(target_os = "macos")]
                let _ = winit::platform::macos::cancel_pending_termination();
                Task::none()
            }
            Message::PageConfirmation(down) => {
                keyboard::scroll_page("ssh-failed-cleanup-details", down)
            }
            Message::MoveFocus(backwards) => keyboard::focus_cycle(None, backwards),
            _ => Task::none(),
        };
    }
    if state.shutdown_pending.is_some() {
        return match message {
            Message::RetryShutdown => {
                state.shutdown_pending = None;
                state.shutdown_started = true;
                stop()
            }
            Message::CloseLocally => state
                .close_requested
                .map_or_else(Task::none, iced::window::close),
            Message::PageConfirmation(down) => {
                keyboard::scroll_page("ssh-pending-cleanup-details", down)
            }
            Message::MoveFocus(backwards) => keyboard::focus_cycle(None, backwards),
            _ => Task::none(),
        };
    }
    if state.shutdown_started {
        return Task::none();
    }
    let task = if let Message::WindowCloseRequested(window) = message {
        state.close_requested.get_or_insert(window);
        state.refreshing = false;
        Task::none()
    } else {
        if state.close_requested.is_some()
            && !matches!(
                &message,
                Message::Loaded(_)
                    | Message::Saved(_)
                    | Message::Removed(_)
                    | Message::Connected { .. }
                    | Message::AccountConfirmed(_)
            )
        {
            return Task::none();
        }
        update_message(state, message, open_terminal)
    };
    if state.close_requested.is_some() && !state.busy {
        state.shutdown_started = true;
        state.busy = true;
        state.refreshing = false;
        return Task::batch([task, stop()]);
    }
    task
}

fn update_message(
    state: &mut State,
    message: Message,
    open_terminal: impl FnOnce(TerminalRequest, u64) -> Task<Message>,
) -> Task<Message> {
    match message {
        Message::Loaded(result) => {
            state.initial_loading = false;
            let previous = host_row_keys(state);
            let changed_groups = state.creating
                && matches!(&result, Ok(data) if
                    state.current_owner.as_ref() != data.owner.as_ref()
                    || state.groups.iter().map(|group| (&group.id, &group.name))
                        .ne(data.groups.iter().map(|group| (&group.id, &group.name))));
            finish_load(state, result, false);
            if state.account_confirmation.is_none()
                && (changed_groups || (!state.creating && previous != host_row_keys(state)))
            {
                return keyboard::reveal_focused(None);
            }
        }
        Message::Saved(result) => {
            // Only the failed, still-open admitted save owns retry focus. A
            // pending window close continues shutdown instead of reopening input.
            let retry_focus = result.is_err()
                && state.creating
                && state.busy
                && !state.refreshing
                && state.close_requested.is_none();
            let exposed = result.is_ok();
            finish_load(state, result, true);
            if exposed {
                state.selected = None;
                state.notice = Some("Shell exposed.".into());
            } else if retry_focus {
                return keyboard::focus("shell-name");
            }
        }
        Message::Removed(result) => {
            let removed = result.is_ok();
            finish_load(state, result, true);
            if removed {
                state.notice = Some("Shell removed.".into());
            }
        }
        Message::AccountConfirmed(result) => {
            let confirmed = result.is_ok();
            finish_load(state, result, false);
            if confirmed {
                state.account_confirmation = None;
                state.error = None;
                state.notice = Some("Shell account confirmed.".into());
            }
        }
        Message::ReviewAccount(id) => {
            if state.busy {
                return Task::none();
            }
            let Some(service) = state
                .services
                .iter()
                .find(|service| service.id == id && service.owner.is_none())
                .cloned()
            else {
                return Task::none();
            };
            let Some(owner) = state.current_owner.clone() else {
                state.error =
                    Some("Refresh Centeral before confirming this shell's account.".into());
                return Task::none();
            };
            state.account_confirmation = Some(AccountConfirmation { service, owner });
            state.creating = false;
            state.selected = None;
            state.error = None;
            state.notice = None;
            return keyboard::focus("cancel-shell-account");
        }
        Message::ConfirmAccount => {
            if state.busy {
                return Task::none();
            }
            let Some(confirmation) = state.account_confirmation.clone() else {
                return Task::none();
            };
            if !confirmation.matches(state) {
                state.error = Some(
                    "The account or saved shell changed. Cancel and review the shell again.".into(),
                );
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            return Task::perform(confirm_account(confirmation), Message::AccountConfirmed);
        }
        Message::WindowCloseRequested(_)
        | Message::ShutdownFinished(_)
        | Message::RetryShutdown
        | Message::CloseLocally
        | Message::ExitWithoutConfirmedCleanup => {}
        Message::Home => {
            if state.busy && !state.refreshing {
                return Task::none();
            }
            state.selected = None;
            state.creating = false;
            state.account_confirmation = None;
        }
        Message::Select(key) => {
            if (state.busy && !state.refreshing)
                || !state.hosts.iter().any(|host| host_key(host) == key)
            {
                return Task::none();
            }
            state.selected = Some(key);
            state.creating = false;
            state.account_confirmation = None;
        }
        Message::Add => {
            if state.busy && !state.refreshing {
                return Task::none();
            }
            if state.creating {
                return keyboard::focus("shell-name");
            }
            state.creating = true;
            state.account_confirmation = None;
            state.draft_owner = state.current_owner.clone();
            state.name_error = None;
            state.error = None;
            state.notice = None;
            state.name.clear();
            state.selected_groups.clear();
            state.draft_service_id = SshEngine::new_service_id();
            return keyboard::focus("shell-name");
        }
        Message::Cancel => {
            if state.busy && !state.refreshing {
                return Task::none();
            }
            if let Some(confirmation) = state.account_confirmation.take() {
                state.error = None;
                return cancel_focus(state, Some(&confirmation));
            }
            if !state.creating {
                return Task::none();
            }
            state.creating = false;
            state.name_error = None;
            state.error = None;
            return cancel_focus(state, None);
        }
        Message::MoveFocus(backwards) => {
            return keyboard::focus_cycle(None, backwards);
        }
        Message::PageConfirmation(down) => {
            if state.account_confirmation.is_some() {
                return keyboard::scroll_page("ssh-account-details", down);
            }
            if state.creating {
                return keyboard::scroll_page(
                    format!("ssh-create-fields:{}", state.draft_service_id),
                    down,
                );
            }
            if let Some(key) = state.selected.as_ref()
                && state.hosts.iter().any(|host| &host_key(host) == key)
            {
                return keyboard::scroll_page(format!("ssh-host-details:{key:?}"), down);
            }
            return keyboard::scroll_page("ssh-local-details", down);
        }
        Message::FeedbackContentResized(size) => {
            state.feedback_scroll.content_height = size.height;
        }
        Message::FeedbackViewportResized(size) => {
            state.feedback_scroll.viewport_height = size.height;
        }
        Message::FeedbackScrolled(generation, y) => {
            if generation == state.feedback_generation {
                state.feedback_scroll.y = y;
            }
        }
        Message::ScrollFeedback(generation, down) => {
            if generation != state.feedback_generation
                || !has_feedback(state)
                || !state.feedback_scroll.can_scroll(down)
            {
                return Task::none();
            }
            return iced::advanced::widget::operate(
                iced::advanced::widget::operation::scrollable::scroll_by(
                    iced::advanced::widget::Id::new(FEEDBACK_SCROLL_ID),
                    iced::advanced::widget::operation::scrollable::AbsoluteOffset {
                        x: 0.0,
                        y: if down { 48.0 } else { -48.0 },
                    },
                ),
            );
        }
        Message::Name(value) => {
            if !state.busy || state.refreshing {
                state.name = value;
                state.name_error = None;
            }
        }
        Message::ToggleGroup(id, yes) => {
            if state.busy && !state.refreshing {
                return Task::none();
            }
            if yes {
                state.selected_groups.insert(id);
            } else if state.selected_groups.remove(&id)
                && state.creating
                && !state.groups.iter().any(|group| group.id == id)
            {
                // The removed row no longer owns focus; keep navigation in the form.
                return keyboard::focus("centeralssh-control-6:");
            }
        }
        Message::Save => {
            if state.busy {
                return Task::none();
            }
            if let Err(error) = validate_service_name(&state.name) {
                state.name_error = Some(error.to_string());
                return keyboard::focus("shell-name");
            }
            state.name_error = None;
            let Some(owner) = state.draft_owner.clone() else {
                state.error = Some(
                    "Refresh Centeral, then reopen Expose Shell to choose its account.".into(),
                );
                return Task::none();
            };
            if state
                .current_owner
                .as_ref()
                .is_some_and(|current| current != &owner)
            {
                state.error = Some("The account changed while this draft was open. Cancel and reopen Expose Shell.".into());
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            return Task::perform(
                save(
                    state.draft_service_id.clone(),
                    state.name.clone(),
                    state.selected_groups.iter().cloned().collect(),
                    owner,
                ),
                Message::Saved,
            );
        }
        Message::Connect(key, owner) => {
            if state.busy || !state.online {
                return Task::none();
            }
            if state.current_owner.as_ref() != Some(&owner) {
                state.error = Some("The Centeral account or device changed or is unavailable. Refresh remote shells, then open the terminal again.".into());
                return Task::none();
            }
            let Some(host) = state
                .hosts
                .iter()
                .find(|host| host_key(host) == key)
                .cloned()
            else {
                return Task::none();
            };
            state.terminal_request = state.terminal_request.wrapping_add(1);
            state.pending_terminal = Some((key, owner.clone()));
            state.busy = true;
            state.error = None;
            return open_terminal(TerminalRequest { host, owner }, state.terminal_request);
        }
        Message::Connected { request, result } => {
            if request != state.terminal_request {
                return Task::none();
            }
            state.pending_terminal = None;
            state.busy = false;
            match result {
                Ok(message) => {
                    state.error = None;
                    state.notice = Some(message);
                }
                Err(error) => state.error = Some(error),
            }
        }
        Message::TerminalExited { request, result } => {
            if request == state.terminal_request
                && state.error.is_none()
                && let Err(error) = result
            {
                state.error = Some(error);
                state.notice = None;
            }
        }
        Message::Remove(id) => {
            if state.busy {
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            state.notice = None;
            return Task::perform(remove(id), Message::Removed);
        }
        Message::AccessibilityRefresh(request) => {
            if state.refresh_accessibility.accept(request)
                && !state.busy
                && state.close_requested.is_none()
                && !state.shutdown_started
                && state.shutdown_failed.is_none()
                && state.shutdown_pending.is_none()
            {
                // Use the same reducer/effect as pointer, keyboard, and timer
                // Refresh. Native activation never replays a stored Message.
                return update_message(state, Message::Refresh, open_terminal);
            }
        }
        Message::Refresh => {
            if !state.busy {
                state.busy = true;
                state.refreshing = true;
                return Task::perform(load(state.restore_pending), Message::Loaded);
            }
        }
        Message::Resized(width) => {
            state.width = width;
            return keyboard::reveal_focused(None);
        }
        Message::Appearance(dark, accent) => {
            state.dark = dark;
            state.accent = accent;
        }
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Message> {
    let content = view_content(state);
    let content = if state.shutdown_failed.is_some()
        || state.shutdown_pending.is_some()
        || (!state.shutdown_started && state.close_requested.is_none())
    {
        keyboard::navigation(None, content)
    } else {
        content
    };
    semantics::root(content)
}

fn view_content(state: &State) -> Element<'_, Message> {
    if let Some(failure) = state.shutdown_failed.as_deref() {
        return failed_shutdown_view(failure);
    }
    if let Some(pending) = state.shutdown_pending.as_deref() {
        return pending_shutdown_view(pending);
    }
    let compact = state.width < 800.0;
    let identity = row![logo_mark(state.accent, 28.0), text("CenteralSSH").size(18)]
        .spacing(10)
        .align_y(iced::Alignment::Center);
    let connection = text(if state.initial_loading {
        "Checking Centeral…"
    } else if state.online {
        "Centeral ready"
    } else {
        "Centeral offline"
    })
    .size(11)
    .style(move |theme| connection_status_style(state, theme));
    let actions = row![
        connection.width(if compact {
            Length::Fill
        } else {
            Length::Shrink
        }),
        {
            let action =
                (!state.busy && state.close_requested.is_none()).then_some(Message::Refresh);
            let keyboard_id = iced::advanced::widget::Id::from(format!(
                "centeralssh-control-0:{}",
                keyboard_target(action.as_ref())
            ));
            let enabled = action.is_some();
            let control = keyboard::keyboard_control_with_temporary_disable(
                keyboard_id.clone(),
                action.clone(),
                state.busy && state.refreshing && state.close_requested.is_none(),
                button(text("Refresh").size(12))
                    .style(button::text)
                    .on_press_maybe(action),
            );
            semantics::refresh_control(&state.refresh_accessibility, keyboard_id, enabled, control)
        },
        {
            let action =
                ((!state.busy || state.refreshing) && state.online).then_some(Message::Add);
            keyboard::keyboard_control(
                format!("centeralssh-control-1:{}", keyboard_target(action.as_ref())),
                action.clone(),
                button(text("Expose Shell").size(12))
                    .style(primary_button_style)
                    .on_press_maybe(action),
            )
        },
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);
    // Keep the actions at the same child position across the responsive layout.
    // A separate wide-only spacer discards their keyboard focus during tree diff.
    let actions = container(actions).width(Length::Fill).align_x(if compact {
        iced::alignment::Horizontal::Left
    } else {
        iced::alignment::Horizontal::Right
    });
    let header: Element<'_, Message> = if compact {
        column![identity, actions]
            .spacing(10)
            .width(Length::Fill)
            .into()
    } else {
        row![identity, actions]
            .spacing(10)
            .align_y(iced::Alignment::Center)
            .into()
    };
    let top = container(header)
        .padding([12, 16])
        .width(Length::Fill)
        .style(floating);

    let local_selected = state.selected.is_none() && !state.creating;
    let mut host_list = column![
        {
            let action = (!state.busy || state.refreshing).then_some(Message::Home);
            keyboard::keyboard_control(
                format!("centeralssh-control-2:{}", keyboard_target(action.as_ref())),
                action.clone(),
                button(text("This device").size(13))
                    .padding(9)
                    .width(Length::Fill)
                    .style(move |theme, status| nav_style(theme, status, local_selected))
                    .on_press_maybe(action),
            )
        },
        text("AVAILABLE HOSTS").size(10)
    ]
    .spacing(6)
    .width(Length::Fill);
    for host in &state.hosts {
        let active = state.selected.as_ref() == Some(&host_key(host)) && !state.creating;
        host_list = host_list.push({
            let action = (!state.busy || state.refreshing).then(|| Message::Select(host_key(host)));
            keyboard::keyboard_control(
                format!("centeralssh-control-3:{}", keyboard_target(action.as_ref())),
                action.clone(),
                button(
                    row![
                        container(
                            text(host.name.chars().next().unwrap_or('S').to_string()).size(12)
                        )
                        .width(32)
                        .height(32)
                        .center_x(32)
                        .center_y(32)
                        .style(accent_well),
                        column![
                            container(text(&host.name).size(13))
                                .width(Length::Fill)
                                .clip(true),
                            container(text(&host.device_name).size(11).color(muted(state)))
                                .width(Length::Fill)
                                .clip(true),
                            text(host_identity_summary(host))
                                .size(10)
                                .color(muted(state))
                                .width(Length::Fill)
                        ]
                        .spacing(2)
                        .width(Length::Fill),
                        text("›").color(state.accent)
                    ]
                    .spacing(9)
                    .align_y(iced::Alignment::Center),
                )
                .padding(9)
                .width(Length::Fill)
                .style(move |t, s| nav_style(t, s, active))
                .on_press_maybe(action),
            )
        });
    }
    let host_list = Element::new(IdentityRows {
        keys: host_row_keys(state),
        content: host_list.into(),
    });
    let sidebar = container(scrollable(host_list).spacing(4).height(Length::Fill))
        .width(if compact { Length::Fill } else { 220.into() })
        .height(if compact { 130.into() } else { Length::Fill })
        .padding([10, 6])
        .style(sidebar_style);
    let detail = if let Some(confirmation) = &state.account_confirmation {
        account_confirmation_view(state, confirmation)
    } else if state.creating {
        create_view(state)
    } else if let Some(index) = state
        .selected
        .as_ref()
        .and_then(|key| state.hosts.iter().position(|host| &host_key(host) == key))
    {
        host_view(state, index)
    } else {
        home_view(state)
    };
    // Discovery must not insert a sidebar above an active form or rebuild its
    // input tree. Return to ordinary host navigation after Cancel or Expose.
    let body: Element<'_, Message> =
        if state.creating || state.account_confirmation.is_some() || state.hosts.is_empty() {
            detail
        } else if compact {
            column![sidebar, detail]
                .spacing(12)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        } else {
            row![sidebar, detail]
                .spacing(12)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };
    let status: Element<'_, Message> = if state.close_requested.is_some() {
        text("Closing shells and finishing owned work…")
            .size(12)
            .into()
    } else if state.error.is_some()
        || state.refresh_error.is_some()
        || !state.publication_notices.is_empty()
        || state.local_state_notice.is_some()
    {
        column(
            state
                .error
                .iter()
                .chain(state.refresh_error.iter())
                .chain(state.publication_notices.iter())
                .chain(state.local_state_notice.iter())
                .map(|error| {
                    text(error)
                        .size(12)
                        .style(danger_text_style)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill)
                        .into()
                }),
        )
        .spacing(4)
        .into()
    } else if let Some(notice) = &state.notice {
        text(notice)
            .size(12)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .into()
    } else {
        Space::new().height(0).into()
    };
    let status: Element<'_, Message> = if !state.online && !state.busy {
        column![
            text("Open Centeral and sign in, then Refresh.")
                .size(12)
                .width(Length::Fill),
            status,
        ]
        .spacing(4)
        .width(Length::Fill)
        .into()
    } else {
        status
    };
    // Long failures remain readable without displacing the detail/actions below the window.
    let generation = state.feedback_generation;
    let status = Sensor::new(
        scrollable(Sensor::new(status).on_resize(Message::FeedbackContentResized))
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::default().spacing(4),
            ))
            .id(FEEDBACK_SCROLL_ID)
            .height(Length::Shrink)
            .width(Length::Fill)
            .on_scroll(move |viewport| {
                Message::FeedbackScrolled(generation, viewport.absolute_offset().y)
            }),
    )
    .on_resize(Message::FeedbackViewportResized);
    let status: Element<'_, Message> = if has_feedback(state) {
        let up = state
            .feedback_scroll
            .can_scroll(false)
            .then_some(Message::ScrollFeedback(generation, false));
        let down = state
            .feedback_scroll
            .can_scroll(true)
            .then_some(Message::ScrollFeedback(generation, true));
        let controls: Element<'_, Message> = if up.is_some() || down.is_some() {
            let up = keyboard::keyboard_control_with_temporary_disable(
                FEEDBACK_UP_ID.to_owned(),
                up.clone(),
                true,
                feedback_occurrence(
                    generation,
                    button(text("Scroll up").size(12))
                        .padding([5, 7])
                        .style(button::text)
                        .on_press_maybe(up),
                ),
            );
            let down = keyboard::keyboard_control_with_temporary_disable(
                FEEDBACK_DOWN_ID.to_owned(),
                down.clone(),
                true,
                feedback_occurrence(
                    generation,
                    button(text("Scroll down").size(12))
                        .padding([5, 7])
                        .style(button::text)
                        .on_press_maybe(down),
                ),
            );
            row![up, down]
                .spacing(2)
                .width(FEEDBACK_CONTROLS_WIDTH)
                .into()
        } else {
            // Keep feedback wrapping stable when paging controls disappear.
            Space::new().width(FEEDBACK_CONTROLS_WIDTH).height(0).into()
        };
        // Row::push drops zero-height children; retain the collapsed gutter.
        iced::widget::Row::from_vec(vec![status.into(), controls])
            .spacing(6)
            .width(Length::Fill)
            .align_y(iced::Alignment::Center)
            .into()
    } else {
        status.into()
    };
    let status = container(status)
        .height(Length::Shrink)
        .max_height(64)
        .width(Length::Fill);
    container(column![top, status, body].spacing(8))
        .padding(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(canvas)
        .into()
}

// Keep complete discovery-row widget trees attached to their semantic identity.
// Iced 0.14 keyed Column still diffs an equal-length reorder positionally.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IdentityRowKey {
    Local,
    Heading,
    Host(HostKey),
    AccessHeading,
    OwnDevices,
    Group(Option<(String, String)>, String),
    UnavailableGroup(Option<(String, String)>, String),
}

fn host_row_keys(state: &State) -> Vec<IdentityRowKey> {
    let mut keys = Vec::with_capacity(state.hosts.len() + 2);
    keys.extend([IdentityRowKey::Local, IdentityRowKey::Heading]);
    keys.extend(
        state
            .hosts
            .iter()
            .map(|host| IdentityRowKey::Host(host_key(host))),
    );
    keys
}

fn group_row_keys(state: &State) -> Vec<IdentityRowKey> {
    let owner = state
        .current_owner
        .as_ref()
        .map(|owner| (owner.account_id.clone(), owner.device_id.clone()));
    let mut keys = vec![IdentityRowKey::AccessHeading, IdentityRowKey::OwnDevices];
    keys.extend(
        state
            .groups
            .iter()
            .map(|group| IdentityRowKey::Group(owner.clone(), group.id.clone())),
    );
    keys.extend(
        unavailable_selected_groups(state)
            .map(|id| IdentityRowKey::UnavailableGroup(owner.clone(), id.to_owned())),
    );
    keys
}

fn unavailable_selected_groups(state: &State) -> impl Iterator<Item = &str> {
    state
        .selected_groups
        .iter()
        .filter(|id| !state.groups.iter().any(|group| group.id == **id))
        .map(String::as_str)
}

struct IdentityRows<'a> {
    keys: Vec<IdentityRowKey>,
    content: Element<'a, Message>,
}

struct IdentityRowsState {
    keys: Vec<IdentityRowKey>,
    unique: bool,
}

impl Widget<Message, Theme, iced::Renderer> for IdentityRows<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<IdentityRowsState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(IdentityRowsState {
            keys: self.keys.clone(),
            unique: self.keys.iter().collect::<BTreeSet<_>>().len() == self.keys.len(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<IdentityRowsState>();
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

// A retained confirmation action must still describe the same account and saved
// shell after discovery. Include the complete target, not only its service ID.
fn review_account_focus_id(service: &ServiceConfig, owner: Option<&ServiceOwner>) -> String {
    format!("review-shell-account:{service:?}:{owner:?}")
}

fn cancel_focus(state: &State, confirmation: Option<&AccountConfirmation>) -> Task<Message> {
    if !state.busy
        && let Some(confirmation) = confirmation.filter(|review| review.matches(state))
    {
        return keyboard::focus(review_account_focus_id(
            &confirmation.service,
            Some(&confirmation.owner),
        ));
    }
    if state.online {
        keyboard::focus("centeralssh-control-1:")
    } else if !state.hosts.is_empty() {
        keyboard::focus("centeralssh-control-2:")
    } else if !state.busy {
        keyboard::focus("centeralssh-control-0:")
    } else {
        // An offline refresh may temporarily leave no enabled navigation action.
        Task::none()
    }
}

fn finish_load(state: &mut State, result: Result<Loaded, LoadFailure>, close_editor: bool) {
    state.busy = false;
    state.refreshing = false;
    match result {
        Ok(data) => {
            state.hosts = data.hosts;
            state.services = data.services;
            state.services_known = true;
            state.groups = data.groups;
            state.online = data.online;
            state.current_owner = data.owner;
            data.publication_notices.apply(state);
            // A read-only refresh cannot prove that saved shell endpoints were
            // restored. Keep retrying publication until a restoring load succeeds.
            if data.retry_local_host {
                state.restore_pending = true;
            } else if data.restored_services {
                state.restore_pending = false;
            }
            if close_editor {
                state.creating = false;
                state.name_error = None;
                state.error = None;
            }
            state.refresh_error = None;
            if state
                .selected
                .as_ref()
                .is_some_and(|key| !state.hosts.iter().any(|host| &host_key(host) == key))
            {
                state.selected = None;
            }
        }
        Err(error) => {
            if let Some(notices) = error.publication_notices {
                notices.apply(state);
            }
            // A failed local host preflight made no Provider observation. Keep
            // the last discovered owner, remote hosts, and connection eligibility.
            if !error.local_host_failure {
                state.current_owner = error.owner;
                state.online = false;
            }
            if let Some(services) = error.services {
                state.services = services;
                state.services_known = true;
            }
            state.restore_pending = true;
            if close_editor {
                state.error = Some(error.message);
            } else {
                state.refresh_error = Some(error.message);
            }
        }
    }
}

fn home_view(state: &State) -> Element<'_, Message> {
    let mut local = column![text("THIS DEVICE").size(10)].spacing(10);
    if state.services.is_empty() {
        local = local.push(
            text(if state.initial_loading {
                "Loading saved shells…"
            } else if !state.services_known {
                "Saved shells unavailable"
            } else {
                "Nothing exposed"
            })
            .size(14),
        );
    }
    for service in &state.services {
        let access = std::iter::once("Your devices")
            .chain(service.group_ids.iter().map(|id| {
                state
                    .groups
                    .iter()
                    .find(|group| &group.id == id)
                    .map(|group| group.name.as_str())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(id.as_str())
            }))
            .collect::<Vec<_>>()
            .join(" + ");
        local = local.push(
            row![
                column![
                    text(&service.name)
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    text(if !service.enabled {
                        "Removal pending · retry to confirm"
                    } else if service.owner.is_none() {
                        "Account confirmation required"
                    } else if state.current_owner.is_none() {
                        "Current account or device unavailable"
                    } else if service.owner.as_ref() != state.current_owner.as_ref() {
                        "Saved for another account or device"
                    } else {
                        "Command shell · no terminal job control"
                    })
                    .size(11)
                    .color(muted(state)),
                    text(format!("Service ID · {}", service.id))
                        .size(11)
                        .color(muted(state))
                        .wrapping(text::Wrapping::Glyph)
                        .width(Length::Fill),
                    text(service.owner.as_ref().map_or_else(
                        || "Saved account · unconfirmed".to_owned(),
                        |owner| format!(
                            "Account · {}\nDevice · {}",
                            owner.account_id, owner.device_id
                        ),
                    ))
                    .size(11)
                    .color(muted(state))
                    .wrapping(text::Wrapping::Glyph)
                    .width(Length::Fill),
                    text(format!("Configured access · {access}"))
                        .size(11)
                        .color(muted(state))
                        .wrapping(text::Wrapping::Glyph)
                        .width(Length::Fill),
                ]
                .spacing(3)
                .width(Length::Fill),
                {
                    let action = (!state.busy).then(|| Message::Remove(service.id.clone()));
                    let remove = keyboard::keyboard_control_with_temporary_disable(
                        format!("centeralssh-control-4:{}", service.id),
                        action.clone(),
                        state.busy && state.refreshing,
                        button(text("Remove").size(11))
                            .style(button::danger)
                            .on_press_maybe(action),
                    );
                    let mut actions = column![remove].spacing(6);
                    if service.owner.is_none() {
                        let confirm = (!state.busy && state.current_owner.is_some())
                            .then(|| Message::ReviewAccount(service.id.clone()));
                        actions = actions.push(keyboard::keyboard_control_with_temporary_disable(
                            review_account_focus_id(service, state.current_owner.as_ref()),
                            confirm.clone(),
                            state.busy
                                && state.refreshing
                                && state.current_owner.is_some()
                                && state.close_requested.is_none()
                                && !state.shutdown_started,
                            button(text("Confirm account").size(11)).on_press_maybe(confirm),
                        ));
                    }
                    actions
                }
            ]
            .align_y(iced::Alignment::Center),
        );
    }
    let empty_hosts: Element<'_, Message> = if state.hosts.is_empty() {
        text(if state.initial_loading {
            "Loading remote shells…"
        } else if !state.online {
            "Remote shells unavailable"
        } else {
            "No remote shells"
        })
        .size(12)
        .color(muted(state))
        .into()
    } else {
        Space::new().height(0).into()
    };
    container(
        scrollable(
            column![
                text("Shells, without a VPN").size(27),
                text("Linked devices are trusted. Groups use Centeral access rules.")
                    .size(12)
                    .color(muted(state)),
                rule::horizontal(1),
                empty_hosts,
                local
            ]
            .spacing(18)
            .width(Length::Fill),
        )
        .id("ssh-local-details")
        .spacing(4)
        .height(Length::Fill),
    )
    .padding(if state.width < 800.0 { 16 } else { 28 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn short_host_id(value: &str) -> String {
    let mut characters = value.chars();
    let mut shortened: String = characters.by_ref().take(8).collect();
    if characters.next().is_some() {
        shortened.push('…');
    }
    shortened
}

fn host_identity_summary(host: &HostRecord) -> String {
    format!(
        "Account {} · Device {} · Service {}",
        short_host_id(&host.account_id),
        short_host_id(&host.device_id),
        short_host_id(&host.service_id),
    )
}

fn host_identity_detail<'a>(label: &'a str, value: &'a str) -> Element<'a, Message> {
    column![
        text(label).size(11),
        text(value)
            .size(12)
            .wrapping(text::Wrapping::Glyph)
            .width(Length::Fill),
    ]
    .spacing(3)
    .width(Length::Fill)
    .into()
}

fn host_view(state: &State, index: usize) -> Element<'_, Message> {
    let Some(host) = state.hosts.get(index) else {
        return home_view(state);
    };
    let content = column![
        text(&host.name)
            .size(29)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(&host.device_name)
            .size(13)
            .color(muted(state))
            .wrapping(text::Wrapping::WordOrGlyph),
        Space::new().height(8),
        rule::horizontal(1),
        metric("SESSION", "Command shell"),
        host_identity_detail("Account ID", &host.account_id),
        host_identity_detail("Device ID", &host.device_id),
        host_identity_detail("Service ID", &host.service_id),
        text("Command streams only. Interactive job control and full-screen terminal apps are unavailable.")
            .size(12).color(muted(state)),
    ].spacing(15).width(Length::Fill);
    let action = {
        let action = state
            .current_owner
            .clone()
            .filter(|_| !state.busy && state.online)
            .map(|owner| Message::Connect(host_key(host), owner));
        // Keep existing keyboard focus through this launch's disabled frame.
        // Completion never assigns focus, so navigation away and terminal handoff win.
        let retain_focus = if let Some((key, owner)) = &state.pending_terminal {
            state.busy
                && !state.refreshing
                && state.selected.as_ref() == Some(key)
                && host_key(host) == *key
                && state.current_owner.as_ref() == Some(owner)
                && !state.creating
                && state.account_confirmation.is_none()
                && state.close_requested.is_none()
                && !state.shutdown_started
                && state.shutdown_pending.is_none()
                && state.shutdown_failed.is_none()
        } else {
            (state.busy && state.refreshing) || !state.online || state.current_owner.is_none()
        };
        keyboard::keyboard_control_with_temporary_disable(
            format!("centeralssh-control-5:{:?}", host_key(host)),
            action.clone(),
            retain_focus,
            button(text(if state.busy && !state.refreshing {
                "Opening…"
            } else {
                "Open terminal"
            }))
            .style(primary_button_style)
            .on_press_maybe(action),
        )
    };
    container(
        column![
            scrollable(content)
                .id(format!("ssh-host-details:{:?}", host_key(host)))
                .spacing(4)
                .height(Length::Fill),
            action
        ]
        .spacing(15),
    )
    .padding(if state.width < 800.0 { 16 } else { 30 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn failed_shutdown_view(failure: &str) -> Element<'_, Message> {
    let details = column![
        text("Shell cleanup could not be confirmed").size(27),
        text("CenteralSSH could not verify that every local shell process stopped. New work is disabled, and closing again cannot retry this cleanup.").size(13),
        text("Original error").size(13),
        text(failure).size(12).wrapping(text::Wrapping::Glyph).width(Length::Fill),
        text("Before restarting CenteralSSH, use your system's process manager to check the shells you started through this app and close any that remain. Also check Centeral for shell registrations that may still be listed.").size(13),
    ].spacing(16).width(Length::Fill);
    let exit = keyboard::keyboard_control(
        "exit-unconfirmed-shell-cleanup",
        Some(Message::ExitWithoutConfirmedCleanup),
        button("Exit without confirmed cleanup").on_press(Message::ExitWithoutConfirmedCleanup),
    );
    container(
        column![
            scrollable(details)
                .id("ssh-failed-cleanup-details")
                .height(Length::Fill),
            text("Exiting does not confirm process or registration cleanup. Shell processes may still be running.")
                .size(13)
                .style(danger_text_style),
            exit,
        ]
        .spacing(16)
        .max_width(620),
    )
    .padding(24)
    .width(Length::Fill)
    .height(Length::Fill)
    .style(canvas)
    .into()
}

fn pending_shutdown_view(pending: &str) -> Element<'_, Message> {
    let details = column![
        text("Shells stopped locally").size(27),
        text("Registration cleanup could not be confirmed. You can retry cleanup or close this app. Saved shell settings are preserved.").size(13),
        text(pending).size(12).wrapping(text::Wrapping::Glyph).width(Length::Fill),
    ].spacing(16).width(Length::Fill);
    let actions = row![
        keyboard::keyboard_control(
            "retry-shell-cleanup",
            Some(Message::RetryShutdown),
            button("Retry cleanup").on_press(Message::RetryShutdown)
        ),
        Space::new().width(Length::Fill),
        keyboard::keyboard_control(
            "close-local-shell-app",
            Some(Message::CloseLocally),
            button("Close app")
                .style(primary_button_style)
                .on_press(Message::CloseLocally)
        ),
    ]
    .spacing(8);
    container(
        column![
            scrollable(details)
                .id("ssh-pending-cleanup-details")
                .height(Length::Fill),
            actions
        ]
        .spacing(18)
        .max_width(620),
    )
    .padding(24)
    .width(Length::Fill)
    .height(Length::Fill)
    .style(canvas)
    .into()
}

fn account_confirmation_view<'a>(
    state: &'a State,
    confirmation: &'a AccountConfirmation,
) -> Element<'a, Message> {
    let valid = confirmation.matches(state);
    let service = &confirmation.service;
    let mut details = column![
        text("Confirm this shell's account").size(27),
        text(&service.name).size(16),
        host_identity_detail("Service ID", &service.id),
        host_identity_detail("Account", &confirmation.owner.account_id),
        host_identity_detail("Device", &confirmation.owner.device_id),
        text(if service.enabled {
            "Confirmation allows this saved shell to be exposed under the account and device shown above."
        } else {
            "This shell remains stopped. Confirmation allows its pending registration cleanup under the account shown above."
        }).size(13),
    ].spacing(14).width(Length::Fill);
    if !valid {
        details = details.push(
            text("The account or saved shell changed. Cancel and review it again.")
                .size(12)
                .style(danger_text_style),
        );
    }
    let cancel = (!state.busy || state.refreshing).then_some(Message::Cancel);
    let confirm = (!state.busy && valid).then_some(Message::ConfirmAccount);
    let actions = row![
        keyboard::keyboard_control(
            "cancel-shell-account",
            cancel.clone(),
            button("Cancel").style(button::text).on_press_maybe(cancel)
        ),
        Space::new().width(Length::Fill),
        keyboard::keyboard_control_with_temporary_disable(
            format!("confirm-shell-account:{confirmation:?}"),
            confirm.clone(),
            state.busy
                && state.refreshing
                && valid
                && state.close_requested.is_none()
                && !state.shutdown_started,
            button(if service.enabled {
                "Confirm and expose"
            } else {
                "Confirm account"
            })
            .style(primary_button_style)
            .on_press_maybe(confirm)
        ),
    ]
    .spacing(8);
    container(
        column![
            scrollable(details)
                .id("ssh-account-details")
                .height(Length::Fill),
            actions
        ]
        .spacing(16)
        .max_width(620),
    )
    .padding(if state.width < 800.0 { 16 } else { 30 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn create_view(state: &State) -> Element<'_, Message> {
    let mut groups = column![
        text("ACCESS").size(10),
        row![
            text("Your devices").size(13),
            Space::new().width(Length::Fill),
            text("Always").size(11).style(always_access_style)
        ]
    ]
    .spacing(9);
    for group in &state.groups {
        groups = groups.push(keyboard::keyboard_control(
            format!("share-group:{}", group.id),
            (!state.busy || state.refreshing).then(|| {
                Message::ToggleGroup(group.id.clone(), !state.selected_groups.contains(&group.id))
            }),
            checkbox(state.selected_groups.contains(&group.id))
                .label(format!("{}\nGroup ID: {}", group.name, group.id))
                .text_wrapping(text::Wrapping::Glyph)
                .width(Length::Fill)
                .on_toggle_maybe((!state.busy || state.refreshing).then(|| {
                    let id = group.id.clone();
                    move |selected| Message::ToggleGroup(id.clone(), selected)
                })),
        ));
    }
    // Keep disappeared selections visible until the user explicitly removes
    // them. Silently dropping them would change the draft's sharing intent.
    for id in unavailable_selected_groups(state) {
        groups = groups.push(keyboard::keyboard_control(
            format!("unavailable-share-group:{id}"),
            (!state.busy || state.refreshing).then(|| Message::ToggleGroup(id.to_owned(), false)),
            checkbox(true)
                .label(format!(
                    "Unavailable group\nGroup ID: {id}\nUncheck to remove from this draft."
                ))
                .text_wrapping(text::Wrapping::Glyph)
                .width(Length::Fill)
                .on_toggle_maybe((!state.busy || state.refreshing).then(|| {
                    let id = id.to_owned();
                    move |_| Message::ToggleGroup(id.clone(), false)
                })),
        ));
    }
    let groups = Element::new(IdentityRows {
        keys: group_row_keys(state),
        content: groups.into(),
    });
    let name_input = text_input("Name (optional)", &state.name)
        .id("shell-name")
        .on_input_maybe((!state.busy || state.refreshing).then_some(Message::Name))
        .on_submit_maybe((!state.busy && state.online).then_some(Message::Save))
        .padding(11)
        .style(focused_input_style);
    let name_input = if !state.busy || state.refreshing {
        name_input.into()
    } else {
        keyboard::disabled(name_input)
    };
    // Keep the input in a stable child position when validation appears.
    let mut name_field = column![text("Name (optional)").size(12), name_input].spacing(6);
    if let Some(error) = &state.name_error {
        name_field = name_field.push(text(error).size(12).style(danger_text_style));
    }
    let owner = state.draft_owner.as_ref().map_or_else(
        || "Account unavailable. Refresh and reopen this form.".to_owned(),
        |owner| {
            format!(
                "Account · {}\nDevice · {}",
                owner.account_id, owner.device_id
            )
        },
    );
    let fields = column![
        text("Expose this system shell").size(27),
        text("Centeral-authenticated devices receive this app's system shell directly. No username or password.")
            .size(12).color(muted(state)),
        name_field,
        text(owner).size(11).color(muted(state)).wrapping(text::Wrapping::Glyph).width(Length::Fill),
        groups,
    ].spacing(15).width(Length::Fill);
    let actions = row![
        {
            let action = (!state.busy || state.refreshing).then_some(Message::Cancel);
            keyboard::keyboard_control(
                format!("centeralssh-control-6:{}", keyboard_target(action.as_ref())),
                action.clone(),
                button(text("Cancel"))
                    .style(button::text)
                    .on_press_maybe(action),
            )
        },
        Space::new().width(Length::Fill),
        {
            let action = (!state.busy && state.online).then_some(Message::Save);
            keyboard::keyboard_control_with_temporary_disable(
                "centeralssh-control-7:",
                action.clone(),
                state.busy && state.refreshing && state.online,
                button(text("Expose"))
                    .style(primary_button_style)
                    .on_press_maybe(action),
            )
        },
    ];
    container(
        column![
            scrollable(fields)
                .id(format!("ssh-create-fields:{}", state.draft_service_id))
                .spacing(4)
                .height(Length::Fill),
            actions,
        ]
        .spacing(15)
        .max_width(620),
    )
    .padding(if state.width < 800.0 { 16 } else { 30 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn metric<'a>(label: &'a str, value: &'a str) -> Element<'a, Message> {
    column![text(label).size(10), text(value).size(14)]
        .spacing(4)
        .into()
}
fn connection_status_style(state: &State, theme: &Theme) -> text::Style {
    if state.initial_loading {
        text::Style {
            color: Some(muted(state)),
        }
    } else if state.online {
        text::Style {
            color: Some(readable_status_color(theme, state.accent)),
        }
    } else {
        danger_text_style(theme)
    }
}

fn readable_status_color(theme: &Theme, accent: Color) -> Color {
    readable_accent_color(theme, accent, ui_tones(theme).surface)
}

fn always_access_style(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(readable_accent_color(
            theme,
            theme.palette().primary,
            ui_tones(theme).raised,
        )),
    }
}

fn readable_accent_color(theme: &Theme, accent: Color, surface: Color) -> Color {
    let tones = ui_tones(theme);
    // Flatten custom accent alpha onto the actual text surface before checking
    // the opaque color sent to the renderer. Preserve already-readable accents.
    let requested = Color::from_rgb(
        accent.r * accent.a + surface.r * (1.0 - accent.a),
        accent.g * accent.a + surface.g * (1.0 - accent.a),
        accent.b * accent.a + surface.b * (1.0 - accent.a),
    );
    if quantized_text_contrast(requested, surface) >= 4.6 {
        return requested;
    }
    for step in 1..=20 {
        let candidate = iced::theme::palette::mix(requested, tones.text, step as f32 / 20.0);
        if quantized_text_contrast(candidate, surface) >= 4.6 {
            return candidate;
        }
    }
    tones.text
}

fn danger_text_style(theme: &Theme) -> text::Style {
    let palette = theme.palette();
    // Keep the theme's danger hue while giving small text contrast on every neutral surface.
    let amount = if theme.extended_palette().is_dark {
        0.10
    } else {
        0.15
    };
    text::Style {
        color: Some(Color::from_rgb(
            palette.danger.r + (palette.text.r - palette.danger.r) * amount,
            palette.danger.g + (palette.text.g - palette.danger.g) * amount,
            palette.danger.b + (palette.text.b - palette.danger.b) * amount,
        )),
    }
}

fn muted(state: &State) -> Color {
    if state.dark {
        Color::from_rgb8(0x92, 0x95, 0x9d)
    } else {
        Color::from_rgb8(0x63, 0x67, 0x70)
    }
}

#[derive(Clone, Copy)]
struct UiTones {
    canvas: Color,
    surface: Color,
    raised: Color,
    soft: Color,
    pressed: Color,
    text: Color,
    line: Color,
}

fn ui_tones(theme: &Theme) -> UiTones {
    if theme.extended_palette().is_dark {
        UiTones {
            canvas: Color::from_rgb8(0x11, 0x12, 0x14),
            surface: Color::from_rgb8(0x18, 0x19, 0x1c),
            raised: Color::from_rgb8(0x1d, 0x1f, 0x23),
            soft: Color::from_rgb8(0x23, 0x25, 0x2a),
            pressed: Color::from_rgb8(0x2a, 0x2d, 0x33),
            text: Color::from_rgb8(0xe7, 0xe8, 0xeb),
            line: Color::from_rgb8(0x2b, 0x2e, 0x34),
        }
    } else {
        UiTones {
            canvas: Color::from_rgb8(0xee, 0xf0, 0xf3),
            surface: Color::from_rgb8(0xf8, 0xf9, 0xfb),
            raised: Color::WHITE,
            soft: Color::from_rgb8(0xf0, 0xf2, 0xf5),
            pressed: Color::from_rgb8(0xe6, 0xe9, 0xee),
            text: Color::from_rgb8(0x24, 0x27, 0x2d),
            line: Color::from_rgb8(0xd9, 0xdd, 0xe4),
        }
    }
}

fn focused_input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    if status != text_input::Status::Disabled
        && let iced::Background::Color(background) = style.background
    {
        style.placeholder = readable_input_placeholder(theme, background, style.placeholder);
    }
    if matches!(status, text_input::Status::Focused { .. }) {
        // A 1px outline can split into two faint rows at fractional positions.
        // Keep one fully painted row and distinguish focus from hover.
        style.border.width = 2.0;
        if let iced::Background::Color(background) = style.background
            && [background, ui_tones(theme).raised]
                .into_iter()
                .any(|surface| quantized_text_contrast(style.border.color, surface) < 3.0)
        {
            // Preserve readable accents and correct only disappearing colors.
            style.border.color = ui_tones(theme).text;
        }
    }
    style
}

fn readable_input_placeholder(theme: &Theme, background: Color, requested: Color) -> Color {
    if quantized_text_contrast(requested, background) >= 4.5 {
        return requested;
    }
    // Keep the placeholder muted while clearing the minimum after 8-bit rounding.
    for step in 1..=20 {
        let candidate =
            iced::theme::palette::mix(requested, theme.palette().text, step as f32 / 20.0);
        if quantized_text_contrast(candidate, background) >= 4.6 {
            return candidate;
        }
    }
    theme.palette().text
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

fn quantized_text_contrast(foreground: Color, background: Color) -> f32 {
    // Test opaque foreground and background colors after 8-bit RGB rounding.
    let pixel = |color: Color| {
        Color::from_rgb8(
            (color.r * 255.0).round() as u8,
            (color.g * 255.0).round() as u8,
            (color.b * 255.0).round() as u8,
        )
    };
    pixel(foreground).relative_contrast(pixel(background))
}

fn canvas(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.canvas.into()),
        text_color: Some(tones.text),
        ..Default::default()
    }
}
fn floating(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.surface.into()),
        text_color: Some(tones.text),
        border: Border {
            radius: 10.into(),
            width: 1.0,
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, 0.12),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}
fn raised(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.raised.into()),
        text_color: Some(tones.text),
        border: Border {
            radius: 12.into(),
            width: 1.0,
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, 0.14),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 16.0,
        },
        ..Default::default()
    }
}
fn accent_well(t: &Theme) -> container::Style {
    container::Style {
        background: Some(t.palette().primary.scale_alpha(0.08).into()),
        border: Border {
            radius: 8.into(),
            width: 1.0,
            color: t.palette().primary.scale_alpha(0.35),
        },
        ..Default::default()
    }
}
fn nav_style(t: &Theme, s: button::Status, active: bool) -> button::Style {
    let tones = ui_tones(t);
    let hovered = matches!(s, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: (active || hovered)
            .then(|| if hovered { tones.pressed } else { tones.soft }.into()),
        text_color: if active || hovered {
            tones.text
        } else {
            muted_from_theme(t)
        },
        border: Border {
            radius: 8.into(),
            width: f32::from(active),
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, if active { 0.12 } else { 0.0 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 5.0,
        },
        ..Default::default()
    }
}

fn sidebar_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        text_color: Some(tones.text),
        border: Border {
            width: 1.0,
            color: tones.line,
            ..Default::default()
        },
        shadow: Shadow {
            color: shadow_color(theme, 0.14),
            offset: Vector::new(5.0, 0.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}

fn shadow_color(theme: &Theme, alpha: f32) -> Color {
    if theme.extended_palette().is_dark {
        Color::BLACK.scale_alpha(alpha)
    } else {
        theme.palette().text.scale_alpha(alpha)
    }
}

fn muted_from_theme(theme: &Theme) -> Color {
    if theme.extended_palette().is_dark {
        Color::from_rgb8(0x92, 0x95, 0x9d)
    } else {
        Color::from_rgb8(0x63, 0x67, 0x70)
    }
}

pub(crate) fn logo_mark(accent: Color, size: f32) -> Element<'static, Message> {
    container(
        row![
            container(Space::new())
                .width(size * 0.2)
                .height(size * 0.2)
                .style(move |_| dot_style(accent)),
            Space::new().width(size * 0.12),
            container(Space::new())
                .width(size * 0.29)
                .height(size * 0.29)
                .style(move |_| dot_style(accent))
        ]
        .align_y(iced::Alignment::Center),
    )
    .width(size)
    .height(size)
    .center_x(size)
    .center_y(size)
    .style(move |_| container::Style {
        background: Some(accent.scale_alpha(0.04).into()),
        border: Border {
            radius: (size * 0.27).into(),
            width: 1.0,
            color: accent.scale_alpha(0.45),
        },
        ..Default::default()
    })
    .into()
}

fn dot_style(accent: Color) -> container::Style {
    container::Style {
        background: Some(accent.into()),
        border: Border {
            radius: 99.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn theme(state: &State) -> Theme {
    let base = if state.dark {
        Palette {
            background: Color::from_rgb8(0x11, 0x12, 0x14),
            text: Color::from_rgb8(0xe7, 0xe8, 0xeb),
            primary: state.accent,
            success: Color::from_rgb8(0x7d, 0xb8, 0x8b),
            warning: Color::from_rgb8(0xd4, 0x9a, 0x55),
            danger: Color::from_rgb8(0xd9, 0x6f, 0x76),
        }
    } else {
        Palette {
            background: Color::from_rgb8(0xee, 0xf0, 0xf3),
            text: Color::from_rgb8(0x24, 0x27, 0x2d),
            primary: state.accent,
            success: Color::from_rgb8(0x48, 0x7c, 0x56),
            warning: Color::from_rgb8(0x9a, 0x69, 0x24),
            danger: Color::from_rgb8(0xb5, 0x4f, 0x58),
        }
    };
    Theme::custom(
        if state.dark {
            "System Dark"
        } else {
            "System Light"
        },
        base,
    )
}
pub fn subscription(state: &State) -> Subscription<Message> {
    Subscription::batch([
        state
            .refresh_accessibility
            .subscription()
            .map(Message::AccessibilityRefresh),
        iced::time::every(Duration::from_secs(8)).map(|_| Message::Refresh),
        Subscription::run(appearance_stream),
        iced::event::listen_with(key_event),
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
        iced::window::close_requests().map(Message::WindowCloseRequested),
    ])
}
fn key_event(
    event: iced::Event,
    status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(key),
            modifiers,
            ..
        }) if status == iced::event::Status::Ignored
            && modifiers.is_empty()
            && matches!(
                key,
                iced::keyboard::key::Named::PageUp | iced::keyboard::key::Named::PageDown
            ) =>
        {
            Some(Message::PageConfirmation(
                key == iced::keyboard::key::Named::PageDown,
            ))
        }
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
        }) => Some(Message::Cancel),
        _ => None,
    }
}

pub(crate) fn appearance_stream() -> impl futures::Stream<Item = Message> {
    mundy::Preferences::stream(mundy::Interest::All).map(|p| {
        let a = p.accent_color.0.map_or(Theme::Dark.palette().primary, |c| {
            Color::from_rgba(c.red as f32, c.green as f32, c.blue as f32, 1.0)
        });
        Message::Appearance(p.color_scheme.is_dark(), a)
    })
}

async fn settle_host_health(
    health: Result<(), String>,
    cleanup: impl std::future::Future<Output = Result<ShutdownCompletion, String>>,
) -> Result<(), String> {
    let Err(error) = health else {
        return Ok(());
    };
    // The current UI operation owns this join and exact publication retirement.
    // A notification by itself never proves cleanup or permits a replacement.
    let detail = match cleanup.await {
        Ok(ShutdownCompletion::Complete) => error,
        Ok(ShutdownCompletion::LocalClosed { registration_error }) => {
            format!("{error}; registration cleanup: {registration_error}")
        }
        Err(cleanup) => format!(
            "{error}; local/publication cleanup: {cleanup}. Close CenteralSSH and follow its cleanup instructions before restarting."
        ),
    };
    Err(detail)
}

async fn load(restore_services: bool) -> Result<Loaded, LoadFailure> {
    let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    load_with_engine(
        &mut engine,
        restore_services,
        async { settle_host_health(crate::shell::check_server().await, shutdown()).await },
        crate::shell::ensure_server,
    )
    .await
}

async fn load_with_engine<Start, Started>(
    engine: &mut SshEngine,
    restore_services: bool,
    host_health: impl std::future::Future<Output = Result<(), String>>,
    start_host: Start,
) -> Result<Loaded, LoadFailure>
where
    Start: FnOnce() -> Started,
    Started: std::future::Future<Output = Result<centeral_sdk::host_control::HostEndpoint, String>>,
{
    let mut owner = None;
    let mut observed_publication_notices = PublicationNoticeUpdate::default();
    let result: Result<Loaded, String> = async {
        // This also runs on the existing eight-second refresh, even when the
        // Provider still considers our process-owned registration confirmed.
        let mut host_failure = host_health.await.err();
        let current = engine
            .current_owner()
            .await
            .map_err(|error| error.to_string())?;
        owner = Some(current.clone());
        let mut restore_services =
            if host_failure.is_none() {
                // A retry request cannot turn an unknown presence state into permission
                // to start a replacement host or retarget a confirmed publication.
                match engine.needs_runtime_restore(&current).await {
                    Ok(needed) => {
                        if engine.services().iter().any(|service| {
                            service.enabled && service.owner.as_ref() == Some(&current)
                        }) {
                            // Clear only the probe warning: this checks eligible local
                            // shells, not skipped foreign or unconfirmed-owner shells.
                            observed_publication_notices.local_state = LocalStateNotice::Cleared;
                        }
                        restore_services || needed
                    }
                    Err(error) => {
                        observed_publication_notices.local_state = LocalStateNotice::Failed(
                            format!("Could not check local shells: {error}. Retrying…"),
                        );
                        false
                    }
                }
            } else {
                false
            };
        if restore_services && engine.services().iter().any(|service| service.enabled) {
            match start_host().await {
                Ok(endpoint) => engine.set_controlled_host(endpoint),
                Err(error) => {
                    // A local listener failure says nothing about remote discovery.
                    // Do not publish without a host; retain intent for the next retry.
                    host_failure = Some(error);
                    restore_services = false;
                }
            }
        }
        let mut retry_local_host = host_failure.is_some()
            || matches!(
                observed_publication_notices.local_state,
                LocalStateNotice::Failed(_)
            );
        if restore_services {
            observed_publication_notices.report =
                Some(match engine.restore_runtime_publications().await {
                    Ok(report) => {
                        observed_publication_notices.local_state = LocalStateNotice::Cleared;
                        report.into_notices()
                    }
                    Err(error) => {
                        restore_services = false;
                        retry_local_host = true;
                        vec![format!("Could not publish shells: {error}")]
                    }
                });
        }
        // A hosting, publication or local-state error does not prove discovery
        // unavailable. Keep uncertain ownership intact for its normal cleanup.
        if let Some(failure) = host_failure {
            observed_publication_notices
                .report
                .get_or_insert_default()
                .push(failure);
        }
        let groups = engine
            .groups()
            .await
            .map_err(|error| format!("Could not load access groups: {error}"))?;
        let hosts = engine
            .discover()
            .await
            .map_err(|error| format!("Could not discover shells: {error}"))?;
        // Preserve successful read-only refresh behavior. A failed local probe
        // supplies only its own warning, never a replacement publication report.
        if !retry_local_host
            && matches!(
                observed_publication_notices.local_state,
                LocalStateNotice::Unobserved
            )
        {
            // A healthy completed refresh after the last eligible shell was
            // removed makes its old check warning inapplicable. A failed refresh
            // above still leaves that unobserved state untouched.
            observed_publication_notices.local_state = LocalStateNotice::Cleared;
        }
        if !matches!(
            observed_publication_notices.local_state,
            LocalStateNotice::Failed(_)
        ) {
            observed_publication_notices.report.get_or_insert_default();
        }
        Ok(Loaded {
            hosts,
            services: engine.services().to_vec(),
            groups,
            online: true,
            restored_services: restore_services,
            retry_local_host,
            owner: owner.clone(),
            publication_notices: observed_publication_notices.clone(),
        })
    }
    .await;
    result.map_err(|message| {
        LoadFailure::from(message)
            .with_services(engine.services())
            .with_owner(owner)
            .with_publication_notices(observed_publication_notices)
    })
}

fn saved_publication_result(mut loaded: Loaded, skipped: Vec<String>) -> Loaded {
    // A post-save load may have observed a newer host failure. Preserve it even
    // when the earlier publication report was successful or repeats a notice.
    let report = loaded.publication_notices.report.get_or_insert_default();
    for notice in skipped {
        if !report.contains(&notice) {
            report.push(notice);
        }
    }
    loaded
}

async fn save(
    id: String,
    name: String,
    groups: Vec<String>,
    owner: ServiceOwner,
) -> Result<Loaded, LoadFailure> {
    validate_service_name(&name).map_err(|error| error.to_string())?;
    let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    if let Err(error) = settle_host_health(crate::shell::check_server().await, shutdown()).await {
        return Err(LoadFailure::from(error)
            .with_services(engine.services())
            .with_local_host_failure());
    }
    let mut current = None;
    let result: Result<_, String> = async {
        current = Some(
            engine
                .current_owner()
                .await
                .map_err(|error| error.to_string())?,
        );
        if current.as_ref() != Some(&owner) {
            return Err(
                "The account changed while this draft was open. Cancel and reopen Expose Shell."
                    .into(),
            );
        }
        let endpoint = crate::shell::ensure_server().await?;
        engine.set_controlled_host(endpoint.clone());
        engine
            .add_or_update_service_owned(&id, name, "127.0.0.1", endpoint.port, groups, owner)
            .await
            .map_err(|error| error.to_string())?;
        engine
            .publish_all()
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    let report = result.map_err(|message| {
        LoadFailure::from(message)
            .with_services(engine.services())
            .with_owner(current.clone())
    })?;
    let loaded = load(false)
        .await
        .map_err(|failure| failure.with_services(engine.services()))?;
    Ok(saved_publication_result(loaded, report.into_notices()))
}

async fn confirm_account(confirmation: AccountConfirmation) -> Result<Loaded, LoadFailure> {
    let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    engine
        .confirm_service_owner(&confirmation.service, &confirmation.owner)
        .await
        .map_err(|error| LoadFailure::from(error.to_string()).with_services(engine.services()))?;
    // Confirming a stopped entry never starts its local host.
    load(confirmation.service.enabled)
        .await
        .map_err(|failure| failure.with_services(engine.services()))
}

async fn remove(id: String) -> Result<Loaded, LoadFailure> {
    let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    engine
        .remove_service(&id)
        .await
        .map_err(|error| LoadFailure::from(error.to_string()).with_services(engine.services()))?;
    load(false)
        .await
        .map_err(|failure| failure.with_services(engine.services()))
}

async fn shutdown() -> Result<ShutdownCompletion, String> {
    let local = crate::shell::shutdown_server().await;
    let remote = SshEngine::stop_runtime_publications()
        .await
        .map_err(|error| error.to_string());
    match (local, remote) {
        (Ok(()), Ok(())) => Ok(ShutdownCompletion::Complete),
        (Ok(()), Err(registration_error)) => {
            Ok(ShutdownCompletion::LocalClosed { registration_error })
        }
        (Err(local), Ok(())) => Err(local),
        (Err(local), Err(remote)) => Err(format!("{local}; registration cleanup: {remote}")),
    }
}

fn connect(target: TerminalRequest, request: u64) -> Task<Message> {
    Task::run(
        terminal_events(target.host.name.clone(), request, async move {
            launch_terminal(&target).await
        }),
        |message| message,
    )
}

fn terminal_events(
    host_name: String,
    request: u64,
    launch: impl std::future::Future<Output = Result<Option<TerminalExit>, String>> + Send + 'static,
) -> impl futures::Stream<Item = Message> {
    iced::stream::channel(2, async move |mut output| {
        match launch.await {
            Ok(exit) => {
                // Acknowledge only the request, before observing the terminal's lifetime.
                if output
                    .send(Message::Connected {
                        request,
                        result: Ok(format!("Requested a terminal for {host_name}")),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                if let Some(exit) = exit {
                    let result = exit
                        .await
                        .unwrap_or_else(|_| Err("could not be observed because its monitor ended".into()))
                        .map_err(|error| {
                            format!("Terminal process for {host_name} {error}. Try Open Terminal again; if no window appears, check your terminal application.")
                        });
                    let _ = output
                        .send(Message::TerminalExited { request, result })
                        .await;
                }
            }
            Err(error) => {
                let _ = output
                    .send(Message::Connected {
                        request,
                        result: Err(error),
                    })
                    .await;
            }
        }
    })
}

fn host_key(host: &HostRecord) -> HostKey {
    (
        host.account_id.clone(),
        host.device_id.clone(),
        host.service_id.clone(),
    )
}

#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
const LINUX_TERMINALS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("kitty", &["--"]),
    ("foot", &["--"]),
    ("alacritty", &["-e"]),
    ("konsole", &["--separate", "-e"]),
    ("xfce4-terminal", &["--disable-server", "-x"]),
    ("gnome-terminal", &["--"]),
    ("xterm", &["-e"]),
];

fn terminal_arguments(target: &TerminalRequest) -> [&str; 12] {
    [
        "connect",
        "--account-id",
        &target.host.account_id,
        "--device-id",
        &target.host.device_id,
        "--local-account-id",
        &target.owner.account_id,
        "--local-device-id",
        &target.owner.device_id,
        "--hold-on-error",
        "--",
        &target.host.service_id,
    ]
}

#[cfg(any(test, target_os = "windows"))]
fn terminal_child_command(
    executable: &std::path::Path,
    key: &TerminalRequest,
) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    command.args(terminal_arguments(key));
    command
}

#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
fn defer_wayland_terminal(
    session_type: Option<&std::ffi::OsStr>,
    wayland_display: Option<&std::ffi::OsStr>,
    wayland_socket: Option<&std::ffi::OsStr>,
) -> bool {
    session_type == Some(std::ffi::OsStr::new("x11"))
        && wayland_display.is_none()
        && wayland_socket.is_none()
}

#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
fn try_linux_terminal<T>(
    executable: &std::path::Path,
    key: &TerminalRequest,
    defer_foot: bool,
    mut spawn: impl FnMut(std::process::Command) -> std::io::Result<T>,
) -> Result<T, String> {
    let mut failures = Vec::new();
    // Prefer X11-capable candidates in an explicit X11 session. Keep foot last:
    // libwayland may still find a nested default compositor without display hints.
    let candidates = LINUX_TERMINALS
        .iter()
        .filter(|(program, _)| !defer_foot || *program != "foot")
        .chain(
            LINUX_TERMINALS
                .iter()
                .filter(|(program, _)| defer_foot && *program == "foot"),
        );
    for (program, prefix) in candidates {
        // Direct argv, inherited environment, and no single-instance/daemon mode:
        // the terminal receives the caller's private XDG/Wayland/DBus environment.
        let mut command = std::process::Command::new(program);
        command
            .args(*prefix)
            .arg(executable)
            .args(terminal_arguments(key));
        match spawn(command) {
            Ok(child) => return Ok(child),
            Err(error) => failures.push(format!("{program}: {error}")),
        }
    }
    Err(format!(
        "Could not open a terminal. Install Kitty, Foot, Alacritty, Konsole, XFCE Terminal, GNOME Terminal or xterm. {}",
        failures.join("; ")
    ))
}

#[cfg(any(test, target_os = "macos"))]
fn quote_shell_argument(argument: &str) -> String {
    format!("'{}'", argument.replace('\'', "'\"'\"'"))
}

#[cfg(any(test, target_os = "macos"))]
fn applescript_string(value: &str) -> String {
    let mut result = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            other => result.push(other),
        }
    }
    result.push('"');
    result
}

#[cfg(any(test, target_os = "macos"))]
fn terminal_shell_command(
    executable: &std::path::Path,
    key: &TerminalRequest,
    provider_endpoint: &std::path::Path,
) -> Result<String, String> {
    let executable = executable
        .to_str()
        .ok_or("Could not open a terminal: executable path is not valid UTF-8")?;
    let endpoint = provider_endpoint
        .to_str()
        .ok_or("Could not open a terminal: Provider endpoint path is not valid UTF-8")?;
    let mut arguments = terminal_arguments(key).to_vec();
    arguments.splice(5..5, ["--provider-endpoint", endpoint]);
    Ok(std::iter::once(executable)
        .chain(arguments)
        .map(quote_shell_argument)
        .collect::<Vec<_>>()
        .join(" "))
}

#[cfg(any(test, target_os = "macos"))]
fn macos_terminal_script(
    executable: &std::path::Path,
    key: &TerminalRequest,
    provider_endpoint: &std::path::Path,
) -> Result<String, String> {
    let shell_command = terminal_shell_command(executable, key, provider_endpoint)?;
    Ok(format!(
        "tell application \"Terminal\" to do script {}",
        applescript_string(&shell_command)
    ))
}

#[cfg(any(all(test, unix), target_os = "macos"))]
fn macos_provider_endpoint() -> Result<std::path::PathBuf, String> {
    // Terminal.app uses its own login-shell environment and working directory.
    // Resolve the SDK contract here, including the ordinary HOME default, rather
    // than copying arbitrary environment variables into a shell command.
    std::path::absolute(centeral_sdk::default_endpoint_path())
        .map_err(|error| format!("Could not resolve the Provider endpoint: {error}"))
}

#[cfg(any(all(test, unix), target_os = "macos"))]
async fn stop_terminal_request(child: &mut tokio::process::Child) -> Result<(), String> {
    if child.try_wait().is_ok_and(|status| status.is_some()) {
        return Ok(());
    }
    let signal = child.start_kill();
    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!("could not reap the owned launcher: {error}")),
        Err(_) => Err(match signal {
            Ok(()) => "owned launcher did not exit within the cleanup deadline".into(),
            Err(error) => format!("could not stop the owned launcher: {error}"),
        }),
    }
}

#[cfg(any(all(test, unix), target_os = "macos"))]
async fn run_terminal_request(
    mut command: tokio::process::Command,
    deadline: std::time::Duration,
) -> Result<(), String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Could not ask Terminal to open: {error}"))?;
    let error = match tokio::time::timeout(deadline, child.wait()).await {
        Ok(Ok(status)) if status.success() => return Ok(()),
        Ok(Ok(status)) => {
            return Err(format!(
                "Could not open Terminal ({status}). Check permission to control Terminal in System Settings, then retry."
            ));
        }
        Ok(Err(error)) => format!("Could not observe the Terminal launch request: {error}"),
        Err(_) => format!("Terminal launch request timed out after {deadline:?}"),
    };
    match stop_terminal_request(&mut child).await {
        Ok(()) => Err(error),
        Err(cleanup) => Err(format!("{error}; {cleanup}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn reap_terminal(child: std::process::Child) -> Result<TerminalExit, String> {
    // Keep ownership even if the reaper thread cannot be created. Only this newly
    // spawned child may be stopped in that exceptional case; no process-name signals.
    let child = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let reaper_child = child.clone();
    let (report, completion) = futures::channel::oneshot::channel();
    match std::thread::Builder::new()
        .name("centeralssh-terminal-reaper".into())
        .spawn(move || {
            let child = reaper_child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(mut child) = child {
                let result = match child.wait() {
                    Ok(status) if status.success() => Ok(()),
                    Ok(status) => Err(format!("exited with {status}")),
                    Err(error) => Err(format!("could not be observed: {error}")),
                };
                // Reaping remains owned here even after the UI receiver has gone away.
                let _ = report.send(result);
            }
        }) {
        Ok(_) => Ok(completion),
        Err(error) => {
            if let Some(mut child) = child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            Err(format!("Could not monitor the new terminal: {error}"))
        }
    }
}

async fn launch_terminal(key: &TerminalRequest) -> Result<Option<TerminalExit>, String> {
    if [
        &key.host.account_id,
        &key.host.device_id,
        &key.host.service_id,
        &key.owner.account_id,
        &key.owner.device_id,
    ]
    .iter()
    .any(|part| part.is_empty() || part.contains('\0'))
    {
        return Err("Could not open a terminal: invalid host identity".into());
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Keep a dedicated native console and literal argv; no Windows Terminal parsing.
        let child = terminal_child_command(&executable, key)
            .creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
            .spawn()
            .map_err(|error| format!("Could not open a terminal: {error}"))?;
        reap_terminal(child).map(Some)
    }
    #[cfg(target_os = "macos")]
    {
        let endpoint = macos_provider_endpoint()?;
        let script = macos_terminal_script(&executable, key, &endpoint)?;
        let mut command = tokio::process::Command::new("osascript");
        command.args(["-e", &script]);
        // Wait only for the AppleScript request, never for the user's terminal session.
        run_terminal_request(command, std::time::Duration::from_secs(60))
            .await
            .map(|()| None)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let defer_foot = defer_wayland_terminal(
            std::env::var_os("XDG_SESSION_TYPE").as_deref(),
            std::env::var_os("WAYLAND_DISPLAY").as_deref(),
            std::env::var_os("WAYLAND_SOCKET").as_deref(),
        );
        let child =
            try_linux_terminal(&executable, key, defer_foot, |mut command| command.spawn())?;
        reap_terminal(child).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Size;

    mod keyboard_navigation_regressions {
        use super::*;
        use futures::FutureExt;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Outcome};
        use iced::keyboard::{self as keys, key};

        type Ui<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;

        fn renderer() -> iced::Renderer {
            futures::executor::block_on(
                <iced::Renderer as iced::advanced::renderer::Headless>::new(
                    iced::Font::default(),
                    16.0.into(),
                    Some("tiny-skia"),
                ),
            )
            .expect("the existing CPU renderer supports widget regressions")
        }

        fn apply(ui: &mut Ui<'_>, renderer: &iced::Renderer, task: Task<Message>) {
            let Some(mut actions) = iced_runtime::task::into_stream(task) else {
                return;
            };
            while let Some(action) = actions.next().now_or_never().expect("synchronous UI task") {
                let iced_runtime::Action::Widget(mut operation) = action else {
                    panic!("navigation must not start work or emit application actions");
                };
                loop {
                    ui.operate(renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        Outcome::None | Outcome::Some(()) => break,
                    }
                }
            }
        }

        fn focused(ui: &mut Ui<'_>, renderer: &iced::Renderer) -> Vec<Id> {
            #[derive(Default)]
            struct Probe(Vec<Id>);
            impl Operation for Probe {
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
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            probe.0
        }

        fn enter(ui: &mut Ui<'_>, renderer: &mut iced::Renderer) -> Vec<Message> {
            enter_with_status(ui, renderer).0
        }

        fn enter_with_status(
            ui: &mut Ui<'_>,
            renderer: &mut iced::Renderer,
        ) -> (Vec<Message>, Vec<iced::event::Status>) {
            let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(key::Named::Enter),
                modified_key: keys::Key::Named(key::Named::Enter),
                physical_key: key::Physical::Code(key::Code::Enter),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &[event],
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            (messages, statuses)
        }

        // Geometry comes from the actual Sensor and Scrollable redraw callbacks.
        fn settle_feedback(
            state: &mut State,
            size: Size,
            mut cache: iced_runtime::user_interface::Cache,
            renderer: &mut iced::Renderer,
        ) -> iced_runtime::user_interface::Cache {
            fn redraw(
                state: &State,
                size: Size,
                cache: iced_runtime::user_interface::Cache,
                renderer: &mut iced::Renderer,
            ) -> (iced_runtime::user_interface::Cache, Vec<Message>) {
                let mut ui = Ui::build(view(state), size, cache, renderer);
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                (ui.into_cache(), messages)
            }

            for _ in 0..8 {
                let (next, messages) = redraw(state, size, cache, renderer);
                cache = next;
                if messages.is_empty() {
                    let (next, messages) = redraw(state, size, cache, renderer);
                    assert!(messages.is_empty(), "settled feedback must remain quiet");
                    return next;
                }
                for message in messages {
                    assert!(
                        matches!(
                            &message,
                            Message::FeedbackContentResized(_)
                                | Message::FeedbackViewportResized(_)
                                | Message::FeedbackScrolled(_, _)
                        ),
                        "redraw emitted unrelated work: {message:?}"
                    );
                    assert_eq!(
                        update_with_feedback(state, message).units(),
                        0,
                        "measurement callbacks must not start work"
                    );
                }
            }
            panic!("feedback geometry did not settle within eight redraws");
        }

        fn feedback_fixture_at_midpoint(
            state: &mut State,
            size: Size,
            renderer: &mut iced::Renderer,
        ) -> iced_runtime::user_interface::Cache {
            let cache = settle_feedback(state, size, Default::default(), renderer);
            let generation = state.feedback_generation;
            let task = update_with_feedback(state, Message::ScrollFeedback(generation, true));
            let mut ui = Ui::build(view(state), size, cache, renderer);
            apply(&mut ui, renderer, task);
            let cache = ui.into_cache();
            let cache = settle_feedback(state, size, cache, renderer);
            assert!(state.feedback_scroll.y > 0.0);
            assert!(
                state.feedback_scroll.y + state.feedback_scroll.viewport_height
                    < state.feedback_scroll.content_height,
                "both directions require genuine remaining scroll range"
            );
            cache
        }

        #[test]
        fn tab_and_activation_in_one_batch_target_the_newly_focused_feedback_control() {
            fn pressed(
                named: key::Named,
                code: key::Code,
                modifiers: keys::Modifiers,
            ) -> iced::Event {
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

            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for reverse in [false, true] {
                    // Establish the real sequential behavior before trying the same
                    // keys in one runtime delivery. Each case gets a fresh widget tree.
                    for serialized in [true, false] {
                        let (mut state, _) = boot();
                        state.width = width;
                        drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                        state.notice =
                            Some("Retained feedback for keyboard navigation.\n".repeat(32));
                        assert!(!state.busy && !state.refreshing && !state.creating);
                        let selected = state.selected.clone();
                        let owner = state.current_owner.clone();
                        let notice = state.notice.clone();
                        let name = state.name.clone();
                        let (origin, target) = if reverse {
                            (FEEDBACK_DOWN_ID, FEEDBACK_UP_ID)
                        } else {
                            (FEEDBACK_UP_ID, FEEDBACK_DOWN_ID)
                        };
                        let size = Size::new(width, 480.0);
                        let cache = feedback_fixture_at_midpoint(&mut state, size, &mut renderer);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(origin));
                        assert_eq!(focused(&mut ui, &renderer), [Id::new(origin)]);
                        let mut cache = ui.into_cache();
                        let events = [
                            pressed(
                                key::Named::Tab,
                                key::Code::Tab,
                                if reverse {
                                    keys::Modifiers::SHIFT
                                } else {
                                    keys::Modifiers::empty()
                                },
                            ),
                            pressed(
                                if reverse {
                                    key::Named::Enter
                                } else {
                                    key::Named::Space
                                },
                                if reverse {
                                    key::Code::Enter
                                } else {
                                    key::Code::Space
                                },
                                keys::Modifiers::empty(),
                            ),
                        ];
                        let mut emitted = Vec::new();
                        let window = iced::window::Id::unique();
                        for (batch_index, batch) in
                            events.chunks(if serialized { 1 } else { 2 }).enumerate()
                        {
                            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                            // In the batched case both events reach the actual view
                            // before any subscription message or Widget task is applied.
                            let (_, statuses) = ui.update(
                                batch,
                                mouse::Cursor::Unavailable,
                                &mut renderer,
                                &mut iced::advanced::clipboard::Null,
                                &mut emitted,
                            );
                            assert_eq!(statuses.len(), batch.len());
                            if !serialized || batch_index == 1 {
                                // Check the emitted target before deferred navigation
                                // can make final focus appear correct after a stale click.
                                assert!(
                                    matches!(
                                        emitted.as_slice(),
                                        [Message::ScrollFeedback(generation, down)]
                                            if *generation == state.feedback_generation
                                                && *down == !reverse
                                    ),
                                    "wrong activation: width={width}, reverse={reverse}, \
                                     serialized={serialized}, emitted={emitted:?}"
                                );
                                assert_eq!(
                                    statuses.last(),
                                    Some(&iced::event::Status::Captured),
                                    "activation must be consumed exactly once"
                                );
                            } else {
                                assert!(emitted.is_empty(), "Tab must not activate a control");
                            }
                            cache = ui.into_cache();

                            let mut navigation = Vec::new();
                            for (event, status) in batch.iter().cloned().zip(statuses) {
                                if let Some(message) = key_event(event, status, window) {
                                    assert!(
                                        matches!(
                                            &message,
                                            Message::MoveFocus(actual_reverse)
                                                if *actual_reverse == reverse
                                        ),
                                        "keyboard routing must only request navigation"
                                    );
                                    navigation.push(update(&mut state, message));
                                }
                            }
                            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                            for task in navigation {
                                // This helper rejects anything except immediate Widget
                                // operations; activation messages are never dispatched.
                                apply(&mut ui, &renderer, task);
                            }
                            assert_eq!(
                                focused(&mut ui, &renderer),
                                [Id::new(target)],
                                "width={width}, reverse={reverse}, serialized={serialized}"
                            );
                            cache = ui.into_cache();
                        }
                        assert_eq!(state.selected, selected);
                        assert_eq!(state.current_owner, owner);
                        assert_eq!(state.notice, notice);
                        assert_eq!(state.name, name);
                        assert!(!state.busy && !state.refreshing && !state.creating);
                    }
                }
            }
        }

        #[test]
        fn tab_preserves_shutdown_and_close_navigation_gates() {
            fn focusable_ids(ui: &mut Ui<'_>, renderer: &iced::Renderer) -> Vec<Id> {
                #[derive(Default)]
                struct Probe(Vec<Id>);
                impl Operation for Probe {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, _: &mut dyn Focusable) {
                        if let Some(id) = id {
                            self.0.push(id.clone());
                        }
                    }
                }
                let mut probe = Probe::default();
                ui.operate(renderer, &mut probe);
                probe.0
            }

            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for reverse in [false, true] {
                    for mode in ["shutdown-gate", "close-gate", "closing-shape"] {
                        let (mut state, _) = boot();
                        state.width = width;
                        let mut data = loaded();
                        data.hosts.push(host("remote", "Retained remote shell"));
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        state.notice = Some("Retained feedback.\n".repeat(32));
                        assert!(!state.busy && !state.refreshing && !state.creating);
                        let origin = if mode == "shutdown-gate" {
                            if reverse {
                                FEEDBACK_DOWN_ID
                            } else {
                                FEEDBACK_UP_ID
                            }
                        } else {
                            "centeralssh-control-2:"
                        };
                        let size = Size::new(width, 480.0);
                        let cache = feedback_fixture_at_midpoint(&mut state, size, &mut renderer);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(origin));
                        assert_eq!(focused(&mut ui, &renderer), [Id::new(origin)]);
                        let cache = ui.into_cache();

                        // The first two fixtures deliberately isolate reducer gates
                        // while controls remain enabled; they are not native closing
                        // flow claims. The last models the actual busy closing shape.
                        state.shutdown_failed = None;
                        state.shutdown_pending = None;
                        if mode == "shutdown-gate" {
                            state.shutdown_started = true;
                            state.close_requested = None;
                        } else {
                            state.shutdown_started = false;
                            state.close_requested = Some(iced::window::Id::unique());
                            if mode == "closing-shape" {
                                state.busy = true;
                                state.refreshing = false;
                            }
                        }
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        let available = focusable_ids(&mut ui, &renderer);
                        let expected = if mode == "closing-shape" {
                            assert!(
                                available.is_empty(),
                                "the busy closing fixture must disable its controls"
                            );
                            Vec::new()
                        } else {
                            let pair = if mode == "shutdown-gate" {
                                [FEEDBACK_UP_ID, FEEDBACK_DOWN_ID]
                            } else {
                                ["centeralssh-control-1:", "centeralssh-control-2:"]
                            };
                            for id in pair {
                                assert!(
                                    available.contains(&Id::new(id)),
                                    "gate isolation requires multiple enabled controls: {mode}"
                                );
                            }
                            vec![Id::new(origin)]
                        };
                        assert_eq!(focused(&mut ui, &renderer), expected);
                        let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                            key: keys::Key::Named(key::Named::Tab),
                            modified_key: keys::Key::Named(key::Named::Tab),
                            physical_key: key::Physical::Code(key::Code::Tab),
                            location: keys::Location::Standard,
                            modifiers: if reverse {
                                keys::Modifiers::SHIFT
                            } else {
                                keys::Modifiers::empty()
                            },
                            text: None,
                            repeat: false,
                        });
                        let mut emitted = Vec::new();
                        let (_, statuses) = ui.update(
                            std::slice::from_ref(&event),
                            mouse::Cursor::Unavailable,
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut emitted,
                        );
                        assert!(emitted.is_empty(), "{mode}");
                        assert_eq!(
                            statuses,
                            [iced::event::Status::Ignored],
                            "a view wrapper must not consume gated Tab: {mode}"
                        );
                        assert_eq!(
                            focused(&mut ui, &renderer),
                            expected,
                            "a view wrapper must not move focus past a reducer gate: {mode}"
                        );
                        let cache = ui.into_cache();
                        let message = key_event(event, statuses[0], iced::window::Id::unique())
                            .expect("ignored Tab retains the existing subscription fallback");
                        assert!(
                            matches!(
                                &message,
                                Message::MoveFocus(actual_reverse) if *actual_reverse == reverse
                            ),
                            "{mode}"
                        );
                        let task = update(&mut state, message);
                        assert_eq!(
                            task.units(),
                            0,
                            "the existing reducer navigation gate must remain closed: {mode}"
                        );
                        drop(task);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        assert_eq!(focused(&mut ui, &renderer), expected, "{mode}");
                    }
                }
            }
        }

        #[test]
        fn background_refresh_preserves_refresh_focus_without_reenabling_the_button() {
            let mut renderer = renderer();
            let refresh_id = Id::new("centeralssh-control-0:");
            for width in [520.0, 1280.0] {
                for failed in [false, true] {
                    for pointer_interaction in [false, true] {
                        let (mut state, _) = boot();
                        state.width = width;
                        drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                        let size = Size::new(width, 480.0);
                        let mut ui = Ui::build(
                            view(&state),
                            size,
                            iced_runtime::user_interface::Cache::default(),
                            &mut renderer,
                        );
                        apply(&mut ui, &renderer, keyboard::focus(refresh_id.clone()));
                        assert_eq!(focused(&mut ui, &renderer), vec![refresh_id.clone()]);
                        let cache = ui.into_cache();
                        // Exercise the timer's production transition without executing I/O.
                        drop(update(&mut state, Message::Refresh));
                        assert!(state.busy && state.refreshing);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        assert_eq!(focused(&mut ui, &renderer), vec![refresh_id.clone()]);
                        assert!(enter(&mut ui, &mut renderer).is_empty());
                        if pointer_interaction {
                            let bounds = inspect_navigation(&mut ui, &renderer)
                                .focused
                                .into_iter()
                                .find(|(id, _)| id == &refresh_id)
                                .expect("temporarily disabled Refresh retains existing focus")
                                .1;
                            let mut messages = Vec::new();
                            let _ = ui.update(
                                &[
                                    iced::Event::Mouse(mouse::Event::ButtonPressed(
                                        mouse::Button::Left,
                                    )),
                                    iced::Event::Mouse(mouse::Event::ButtonReleased(
                                        mouse::Button::Left,
                                    )),
                                ],
                                mouse::Cursor::Available(bounds.center()),
                                &mut renderer,
                                &mut iced::advanced::clipboard::Null,
                                &mut messages,
                            );
                            assert!(
                                messages.is_empty(),
                                "busy Refresh must remain pointer-inert"
                            );
                            assert!(focused(&mut ui, &renderer).is_empty());
                        }
                        let cache = ui.into_cache();
                        let result = if failed {
                            Err("Discovery unavailable".into())
                        } else {
                            Ok(loaded())
                        };
                        drop(update(&mut state, Message::Loaded(result)));
                        assert!(!state.busy && !state.refreshing);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        if pointer_interaction {
                            assert!(
                                focused(&mut ui, &renderer).is_empty(),
                                "completion must not reclaim focus"
                            );
                            assert!(enter(&mut ui, &mut renderer).is_empty());
                        } else {
                            assert_eq!(focused(&mut ui, &renderer), vec![refresh_id.clone()]);
                            assert!(matches!(
                                enter(&mut ui, &mut renderer).as_slice(),
                                [Message::Refresh]
                            ));
                        }
                    }
                }
            }
        }

        #[test]
        fn account_confirmation_refresh_preserves_only_the_same_uninterrupted_target() {
            fn control(ui: &mut Ui<'_>, renderer: &iced::Renderer, label: &str) -> (Id, Rectangle) {
                #[derive(Default)]
                struct Probe {
                    controls: Vec<(Id, Rectangle)>,
                    text: Vec<(String, Rectangle)>,
                }
                impl Operation for Probe {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn focusable(
                        &mut self,
                        id: Option<&Id>,
                        bounds: Rectangle,
                        _: &mut dyn Focusable,
                    ) {
                        if let Some(id) = id {
                            self.controls.push((id.clone(), bounds));
                        }
                    }
                    fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                        self.text.push((text.to_owned(), bounds));
                    }
                }
                let mut probe = Probe::default();
                ui.operate(renderer, &mut probe);
                let labels: Vec<_> = probe
                    .text
                    .iter()
                    .filter(|(text, _)| text == label)
                    .collect();
                assert_eq!(labels.len(), 1, "one visible target label");
                let point = labels[0].1.center();
                let controls: Vec<_> = probe
                    .controls
                    .into_iter()
                    .filter(|(_, bounds)| bounds.contains(point))
                    .collect();
                assert_eq!(controls.len(), 1, "one focusable control owns the label");
                controls.into_iter().next().unwrap()
            }

            fn click(
                ui: &mut Ui<'_>,
                renderer: &mut iced::Renderer,
                bounds: Rectangle,
                size: Size,
            ) -> Vec<Message> {
                let point = bounds.center();
                assert!(Rectangle::with_size(size).contains(point));
                let events = [
                    iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ];
                let mut messages = Vec::new();
                let _ = ui.update(
                    &events,
                    mouse::Cursor::Available(point),
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                messages
            }

            fn assert_action(messages: &[Message], review: bool, service: &str) {
                if review {
                    assert!(matches!(messages, [Message::ConfirmAccount]));
                } else {
                    assert!(matches!(messages, [Message::ReviewAccount(id)] if id == service));
                }
            }

            let mut renderer = renderer();
            // One short service keeps both buttons fully visible for pointer
            // checks; this test covers routing/state ownership, not layout sizes.
            let size = Size::new(1080.0, 760.0);
            for review in [false, true] {
                for mode in [
                    "success",
                    "error",
                    "pointer",
                    "account",
                    "device",
                    "owner-missing",
                    "service",
                    "removed",
                    "replacement-review",
                    "closing",
                ] {
                    if mode == "replacement-review" && !review {
                        continue;
                    }
                    let (mut state, _) = boot();
                    state.width = size.width;
                    let mut data = loaded();
                    data.services = vec![ServiceConfig {
                        terminal_protocol: None,
                        id: "legacy-shell".into(),
                        name: "Legacy shell".into(),
                        host: "127.0.0.1".into(),
                        port: 22,
                        group_ids: vec![],
                        enabled: true,
                        owner: None,
                    }];
                    let service = data.services[0].clone();
                    let owner = data.owner.clone().expect("fixture has an observed owner");
                    drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                    if review {
                        drop(update(
                            &mut state,
                            Message::ReviewAccount(service.id.clone()),
                        ));
                        assert!(state.account_confirmation.as_ref().unwrap().matches(&state));
                    }
                    let label = if review {
                        "Confirm and expose"
                    } else {
                        "Confirm account"
                    };
                    let mut ui = Ui::build(view(&state), size, Default::default(), &mut renderer);
                    // Discover the actual control, so the test works before and
                    // after semantic IDs are added to the production view.
                    let (id, bounds) = control(&mut ui, &renderer, label);
                    apply(&mut ui, &renderer, keyboard::focus(id.clone()));
                    assert_eq!(
                        focused(&mut ui, &renderer).as_slice(),
                        std::slice::from_ref(&id)
                    );
                    assert_action(&enter(&mut ui, &mut renderer), review, &service.id);
                    if mode == "pointer" {
                        // Positive hit-test control: this same visible button
                        // really activates before it becomes disabled.
                        assert_action(
                            &click(&mut ui, &mut renderer, bounds, size),
                            review,
                            &service.id,
                        );
                    }
                    let cache = ui.into_cache();
                    // Construct but never poll the asynchronous discovery task.
                    drop(update(&mut state, Message::Refresh));
                    assert!(state.busy && state.refreshing);
                    let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                    assert_eq!(
                        focused(&mut ui, &renderer).as_slice(),
                        std::slice::from_ref(&id),
                        "refresh lost the same target: review={review}, mode={mode}"
                    );
                    assert!(enter(&mut ui, &mut renderer).is_empty());
                    assert_eq!(
                        focused(&mut ui, &renderer).as_slice(),
                        std::slice::from_ref(&id)
                    );
                    if mode == "pointer" {
                        let (disabled_id, bounds) = control(&mut ui, &renderer, label);
                        assert_eq!(disabled_id, id);
                        assert!(click(&mut ui, &mut renderer, bounds, size).is_empty());
                        assert!(focused(&mut ui, &renderer).is_empty());
                    }
                    let cache = ui.into_cache();
                    match mode {
                        "error" | "owner-missing" => {
                            let mut failure = LoadFailure::from("Discovery retry failed")
                                .with_services(&data.services);
                            if mode == "error" {
                                failure = failure.with_owner(Some(owner.clone()));
                            }
                            drop(update(&mut state, Message::Loaded(Err(failure))));
                            assert!(!state.online);
                            assert_eq!(
                                state.current_owner,
                                (mode == "error").then(|| owner.clone())
                            );
                        }
                        "closing" => {
                            // Refresh is still owned work: real close handling
                            // stops temporary retention without polling shutdown.
                            drop(update(
                                &mut state,
                                Message::WindowCloseRequested(iced::window::Id::unique()),
                            ));
                            assert!(state.busy && !state.refreshing);
                            assert!(state.close_requested.is_some());
                            assert!(!state.shutdown_started);
                        }
                        _ => {
                            let mut next = data.clone();
                            match mode {
                                "account" => {
                                    next.owner.as_mut().unwrap().account_id =
                                        "other-account".into();
                                }
                                "device" => {
                                    next.owner.as_mut().unwrap().device_id = "other-device".into();
                                }
                                "service" => {
                                    // Same service ID, different complete target.
                                    next.services[0].name = "Edited legacy shell".into();
                                }
                                "removed" => next.services.clear(),
                                "replacement-review" => {
                                    next.services[0].id = "replacement-shell".into();
                                    next.services[0].name = "Replacement shell".into();
                                    // A different, valid review must not inherit
                                    // the first review's cached Confirm focus.
                                    state.account_confirmation = Some(AccountConfirmation {
                                        service: next.services[0].clone(),
                                        owner: owner.clone(),
                                    });
                                }
                                "success" | "pointer" => {}
                                _ => unreachable!(),
                            }
                            drop(update(&mut state, Message::Loaded(Ok(next))));
                        }
                    }
                    if mode != "closing" {
                        assert!(!state.busy && !state.refreshing);
                    }
                    let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                    if matches!(mode, "success" | "error") {
                        assert_eq!(
                            focused(&mut ui, &renderer).as_slice(),
                            std::slice::from_ref(&id)
                        );
                        assert_action(&enter(&mut ui, &mut renderer), review, &service.id);
                        assert_eq!(state.current_owner.as_ref(), Some(&owner));
                        assert_eq!(state.services, data.services);
                    } else {
                        assert!(
                            focused(&mut ui, &renderer).is_empty(),
                            "interrupted or changed target reclaimed focus: review={review}, mode={mode}"
                        );
                        assert!(
                            enter(&mut ui, &mut renderer).is_empty(),
                            "old focus activated another target: review={review}, mode={mode}"
                        );
                    }
                    if mode == "replacement-review" {
                        assert!(state.account_confirmation.as_ref().unwrap().matches(&state));
                    }
                    // Emitted confirmation actions are never dispatched: no
                    // exposure, configuration write or connection is performed.
                }
            }
        }

        fn visible_text(state: &State, renderer: &mut iced::Renderer) -> Vec<String> {
            #[derive(Default)]
            struct TextProbe(Vec<String>);
            impl Operation for TextProbe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn text(&mut self, _: Option<&Id>, _: Rectangle, value: &str) {
                    self.0.push(value.to_owned());
                }
            }
            let mut ui = Ui::build(
                view(state),
                Size::new(state.width, 480.0),
                iced_runtime::user_interface::Cache::default(),
                renderer,
            );
            let mut probe = TextProbe::default();
            ui.operate(renderer, &mut probe);
            probe.0
        }

        #[test]
        fn invalid_name_footer_submission_reveals_name_and_error() {
            use iced::advanced::renderer::Headless;
            use std::io::Write as _;

            #[derive(Default)]
            struct NameProbe {
                field: Option<Rectangle>,
                error: Option<Rectangle>,
            }
            impl Operation for NameProbe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                    if id == Some(&Id::new("shell-name")) {
                        assert!(self.field.replace(bounds).is_none());
                    }
                }
                fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                    if value.contains("shell name must be at most 256 UTF-8 bytes") {
                        assert!(self.error.replace(bounds).is_none());
                    }
                }
            }
            fn geometry(
                ui: &mut Ui<'_>,
                renderer: &iced::Renderer,
                scroll_id: &Id,
            ) -> (Rectangle, Vector, Rectangle, Option<Rectangle>) {
                let navigation = inspect_navigation(ui, renderer);
                let scrolls: Vec<_> = navigation
                    .scrolls
                    .iter()
                    .filter(|row| row.0.as_ref() == Some(scroll_id))
                    .collect();
                assert_eq!(scrolls.len(), 1, "one actual create-form scrollable");
                let (_, viewport, _, offset) = *scrolls[0];
                let mut name = NameProbe::default();
                ui.operate(renderer, &mut name);
                let visible = |bounds: Rectangle| Rectangle {
                    x: bounds.x - offset.x,
                    y: bounds.y - offset.y,
                    ..bounds
                };
                (
                    viewport,
                    offset,
                    visible(name.field.expect("mounted Name input")),
                    name.error.map(visible),
                )
            }
            fn capture(
                ui: &mut Ui<'_>,
                renderer: &mut iced::Renderer,
                actual_theme: &Theme,
                stage: &str,
            ) {
                let Some(directory) = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR")
                else {
                    return;
                };
                let directory = std::path::PathBuf::from(directory);
                assert!(
                    directory.is_dir(),
                    "capture directory must already be owned by this run"
                );
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(
                    messages.is_empty(),
                    "capture redraw must not start application work"
                );
                ui.draw(
                    renderer,
                    actual_theme,
                    &renderer::Style {
                        text_color: actual_theme.palette().text,
                    },
                    mouse::Cursor::Unavailable,
                );
                let pixels = renderer.screenshot(
                    Size::new(520, 480),
                    1.0,
                    actual_theme.palette().background,
                );
                assert_eq!(pixels.len(), 520 * 480 * 4);
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(directory.join(format!("ssh-footer-validation-{stage}-520x480-1x.rgba")))
                    .expect("capture path must be fresh")
                    .write_all(&pixels)
                    .expect("retain the actual widget pixels");
            }
            fn inside(inner: Rectangle, outer: Rectangle) -> bool {
                inner.width > 0.0
                    && inner.height > 0.0
                    && inner.x >= outer.x - 1.0
                    && inner.y >= outer.y - 1.0
                    && inner.x + inner.width <= outer.x + outer.width + 1.0
                    && inner.y + inner.height <= outer.y + outer.height + 1.0
            }

            let size = Size::new(520.0, 480.0);
            let mut renderer = renderer();
            let (mut state, _) = boot();
            state.width = size.width;
            state.dark = false;
            state.accent = Theme::Light.palette().primary;
            let mut data = loaded();
            data.groups = (0..12)
                .map(|index| GroupRecord {
                    id: format!("group-{index}"),
                    name: format!("Group {index}"),
                    members: vec![],
                    resources: vec![],
                    created_at: 0,
                })
                .collect();
            let loaded_feedback = update_with_feedback(&mut state, Message::Loaded(Ok(data)));
            let initial_focus = update_with_feedback(&mut state, Message::Add);
            assert_eq!(
                update_with_feedback(&mut state, Message::Name("x".repeat(257))).units(),
                0
            );
            let owner = state.draft_owner.clone();
            let draft = state.draft_service_id.clone();
            let groups = state.groups.clone();
            let scroll_id = Id::from(format!("ssh-create-fields:{draft}"));
            let actual_theme = theme(&state);
            let cache = settle_feedback(&mut state, size, Default::default(), &mut renderer);
            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
            apply(&mut ui, &renderer, loaded_feedback);
            apply(&mut ui, &renderer, initial_focus);
            assert_eq!(focused(&mut ui, &renderer), [Id::new("shell-name")]);

            // Traverse real mounted controls; each group focus reveals its row.
            for index in 0..12 {
                apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                assert_eq!(
                    focused(&mut ui, &renderer),
                    [Id::from(format!("share-group:group-{index}"))]
                );
            }
            for id in ["centeralssh-control-6:", "centeralssh-control-7:"] {
                apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                assert_eq!(focused(&mut ui, &renderer), [Id::new(id)]);
            }
            let (before_viewport, before_offset, before_field, before_error) =
                geometry(&mut ui, &renderer, &scroll_id);
            assert!(before_offset.y > 0.0);
            assert!(
                before_field.y + before_field.height < before_viewport.y,
                "precondition: Name is entirely above the viewport: field={before_field:?}, viewport={before_viewport:?}, offset={before_offset:?}"
            );
            assert!(before_error.is_none());
            let footer = inspect_navigation(&mut ui, &renderer).focused;
            assert_eq!(footer.len(), 1);
            assert!(
                inside(footer[0].1, Rectangle::with_size(size)),
                "Expose remains visible outside the scrolling form"
            );
            capture(&mut ui, &mut renderer, &actual_theme, "before");
            let mut messages = enter(&mut ui, &mut renderer);
            assert!(
                matches!(messages.as_slice(), [Message::Save]),
                "actual footer activation emits exactly one Save: {messages:?}"
            );
            let cache = ui.into_cache();

            let task = update_with_feedback(&mut state, messages.remove(0));
            assert!(state.creating && state.online && !state.busy && !state.refreshing);
            assert_eq!(state.name, "x".repeat(257));
            assert!(
                state.name_error.as_deref().is_some_and(
                    |error| error.contains("shell name must be at most 256 UTF-8 bytes")
                )
            );
            assert_eq!(state.draft_owner, owner);
            assert_eq!(state.draft_service_id, draft);
            assert_eq!(state.groups, groups);
            assert!(
                state.selected_groups.is_empty()
                    && state.services.is_empty()
                    && state.hosts.is_empty()
            );
            let cache = settle_feedback(&mut state, size, cache, &mut renderer);
            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
            // apply rejects non-widget actions or asynchronous work: validation
            // may focus/reveal the invalid field but must not expose a shell.
            apply(&mut ui, &renderer, task);
            let (viewport, offset, field, error) = geometry(&mut ui, &renderer, &scroll_id);
            let error = error.expect("the inline validation error is mounted");
            let actual_focus = focused(&mut ui, &renderer);
            // Preserve the original failure image before its expected assertion.
            capture(&mut ui, &mut renderer, &actual_theme, "after");
            assert!(
                actual_focus == [Id::new("shell-name")]
                    && inside(field, viewport)
                    && inside(error, viewport),
                "footer validation must focus and reveal Name plus its error: focus={actual_focus:?}, field={field:?}, error={error:?}, viewport={viewport:?}, offset={offset:?}"
            );
        }

        #[test]
        fn minimum_create_form_keeps_name_label_and_actions_visible_with_optional_captures() {
            use iced::advanced::renderer::Headless;
            use iced::advanced::widget::operation::Scrollable;
            use std::io::Write as _;

            struct Probe {
                scroll_id: Id,
                scroll: Option<(Rectangle, Vector)>,
                caption: Option<Rectangle>,
                error: Option<Rectangle>,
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
                    } else if value.contains("shell name must be at most 256 UTF-8 bytes") {
                        assert!(self.error.replace(bounds).is_none());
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
            let capture_directory = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR")
                .map(std::path::PathBuf::from);
            if let Some(directory) = &capture_directory {
                assert!(
                    directory.is_dir(),
                    "capture directory must be pre-created by this run"
                );
            }

            for width in [520.0, 1080.0] {
                let size = Size::new(width, 480.0);
                let root = Rectangle::with_size(size);
                for dark in [false, true] {
                    let (mut state, _) = boot();
                    state.width = width;
                    state.dark = dark;
                    state.accent = if dark { Theme::Dark } else { Theme::Light }
                        .palette()
                        .primary;
                    assert_eq!(update(&mut state, Message::Loaded(Ok(loaded()))).units(), 0);
                    let mut initial_focus = Some(update(&mut state, Message::Add));
                    let owner = state.draft_owner.clone();
                    let draft = state.draft_service_id.clone();
                    let mut cache = iced_runtime::user_interface::Cache::default();
                    for stage in ["blank", "filled", "error"] {
                        if stage == "filled" {
                            assert_eq!(
                                update(&mut state, Message::Name("Project shell".into())).units(),
                                0
                            );
                        } else if stage == "error" {
                            assert_eq!(
                                update(&mut state, Message::Name("x".repeat(257))).units(),
                                0
                            );
                            initial_focus = Some(update(&mut state, Message::Save));
                        }
                        assert!(state.creating && !state.busy && !state.refreshing);
                        assert!(state.services.is_empty() && state.hosts.is_empty());
                        assert_eq!(state.draft_owner, owner);
                        assert_eq!(state.draft_service_id, draft);
                        assert!(state.selected_groups.is_empty());
                        assert_eq!(state.name_error.is_some(), stage == "error");
                        assert_eq!(
                            state.name,
                            match stage {
                                "blank" => String::new(),
                                "filled" => "Project shell".into(),
                                _ => "x".repeat(257),
                            }
                        );
                        let actual_theme = theme(&state);
                        cache = settle_feedback(&mut state, size, cache, &mut renderer);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        if let Some(focus) = initial_focus.take() {
                            apply(&mut ui, &renderer, focus);
                        }
                        assert_eq!(focused(&mut ui, &renderer), [Id::new("shell-name")]);
                        let mut probe = Probe {
                            scroll_id: Id::from(format!(
                                "ssh-create-fields:{}",
                                state.draft_service_id
                            )),
                            scroll: None,
                            caption: None,
                            error: None,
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
                        let field = visible(probe.control("shell-name"));
                        assert_inside(caption, viewport, "Name caption");
                        assert_inside(field, viewport, "Name field");
                        assert!(caption.y + caption.height <= field.y + 1.0);
                        if stage == "error" {
                            let error = visible(probe.error.expect("local name validation"));
                            assert_inside(error, viewport, "name error");
                            assert!(error.y >= field.y + field.height - 1.0);
                        } else {
                            assert!(probe.error.is_none());
                        }
                        for id in ["centeralssh-control-6:", "centeralssh-control-7:"] {
                            let action = probe.control(id);
                            assert_inside(action, root, id);
                            assert!(
                                action.y >= viewport.y + viewport.height - 1.0,
                                "{id} must remain below the scrolling form"
                            );
                        }
                        // Iced resolves active/focused styles on this same UI's redraw.
                        let mut messages = Vec::new();
                        let _ = ui.update(
                            &[iced::Event::Window(iced::window::Event::RedrawRequested(
                                std::time::Instant::now(),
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
                        // Check the default focus outline at 1x even without exports.
                        // Keep the same eight optional captures; wide cases assert layout.
                        if width == 520.0 {
                            for scale in [1_u32, 2] {
                                if scale == 2 && (stage != "filled" || capture_directory.is_none())
                                {
                                    continue;
                                }
                                let physical = Size::new(520 * scale, 480 * scale);
                                let pixels = renderer.screenshot(
                                    physical,
                                    scale as f32,
                                    actual_theme.palette().background,
                                );
                                if let Some(directory) = &capture_directory {
                                    let appearance = if dark { "dark" } else { "light" };
                                    let path = directory.join(format!(
                                        "ssh-create-{appearance}-{stage}-520x480-{scale}x.rgba"
                                    ));
                                    std::fs::OpenOptions::new()
                                        .write(true)
                                        .create_new(true)
                                        .open(path)
                                        .expect("capture path must be fresh and owned by this run")
                                        .write_all(&pixels)
                                        .expect("write the actual offscreen RGBA pixels");
                                }
                                assert_eq!(
                                    pixels.len(),
                                    physical.width as usize * physical.height as usize * 4
                                );
                                if scale == 1 {
                                    let focused_style = focused_input_style(
                                        &actual_theme,
                                        text_input::Status::Focused { is_hovered: false },
                                    );
                                    assert_eq!(focused_style.border.width, 2.0);
                                    assert_eq!(focused_style.border.color.a, 1.0);
                                    let iced::Background::Color(fill) = focused_style.background
                                    else {
                                        panic!("the default name field requires a solid fill");
                                    };
                                    assert_eq!(fill.a, 1.0);
                                    let x = (field.x + field.width / 2.0).round() as u32;
                                    let top = field.y.round() as u32;
                                    let edge_y = field.y.ceil() as u32;
                                    assert!(
                                        edge_y as f32 >= field.y
                                            && edge_y as f32 + 1.0
                                                <= field.y + focused_style.border.width
                                    );
                                    assert!(
                                        top >= 3 && top + 5 < physical.height && x < physical.width
                                    );
                                    let pixel = |y: u32| {
                                        let start = ((y * physical.width + x) * 4) as usize;
                                        let rgba = &pixels[start..start + 4];
                                        assert_eq!(rgba[3], 255);
                                        Color::from_rgb8(rgba[0], rgba[1], rgba[2])
                                    };
                                    // This row is selected from the stroke geometry,
                                    // before reading pixels; no search for a darker edge.
                                    let edge = pixel(edge_y);
                                    let inside = pixel(top + 5);
                                    let outside = pixel(top - 3);
                                    let diagnostic = format!(
                                        "default accent, dark={dark}, stage={stage}, field={field:?}, x={x}, edge_y={edge_y}, border={:?}, edge_rgb={:?}, inside_rgb={:?}, outside_rgb={:?}, edge_inside_ratio={}, edge_outside_ratio={}",
                                        focused_style.border,
                                        edge.into_rgba8(),
                                        inside.into_rgba8(),
                                        outside.into_rgba8(),
                                        quantized_text_contrast(edge, inside),
                                        quantized_text_contrast(edge, outside),
                                    );
                                    assert!(
                                        quantized_text_contrast(edge, inside) >= 3.0,
                                        "{diagnostic}"
                                    );
                                    assert!(
                                        quantized_text_contrast(edge, outside) >= 3.0,
                                        "{diagnostic}"
                                    );
                                }
                            }
                        }
                        cache = ui.into_cache();
                    }
                }
            }

            // Keep the default-accent captures above. These additional pairs
            // exercise actual opaque OS-accent edge cases on the same live UI.
            for (dark, accent, label) in [
                (true, Color::BLACK, "black-dark"),
                (false, Color::WHITE, "white-light"),
            ] {
                let size = Size::new(520.0, 480.0);
                let (mut state, _) = boot();
                state.width = size.width;
                state.dark = dark;
                state.accent = accent;
                assert_eq!(update(&mut state, Message::Loaded(Ok(loaded()))).units(), 0);
                let initial_focus = update(&mut state, Message::Add);
                assert_eq!(
                    update(&mut state, Message::Name("Project shell".into())).units(),
                    0
                );
                let owner = state.draft_owner.clone();
                let draft = state.draft_service_id.clone();
                let actual_theme = theme(&state);
                let cache = settle_feedback(
                    &mut state,
                    size,
                    iced_runtime::user_interface::Cache::default(),
                    &mut renderer,
                );
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                apply(&mut ui, &renderer, initial_focus);
                let mut focused_edge = None;
                let mut sampled_edge_y = None;
                for (is_focused, focus_label) in [(true, "focused"), (false, "unfocused")] {
                    if !is_focused {
                        // Move focus only: do not activate Cancel or mutate the draft.
                        apply(
                            &mut ui,
                            &renderer,
                            keyboard::focus("centeralssh-control-6:"),
                        );
                    }
                    assert_eq!(
                        focused(&mut ui, &renderer),
                        [Id::new(if is_focused {
                            "shell-name"
                        } else {
                            "centeralssh-control-6:"
                        })]
                    );
                    let mut probe = Probe {
                        scroll_id: Id::from(format!(
                            "ssh-create-fields:{}",
                            state.draft_service_id
                        )),
                        scroll: None,
                        caption: None,
                        error: None,
                        controls: Vec::new(),
                    };
                    ui.operate(&renderer, &mut probe);
                    let (viewport, offset) =
                        probe.scroll.expect("actual name field scroll viewport");
                    let bounds = probe.control("shell-name");
                    let field = Rectangle {
                        x: bounds.x - offset.x,
                        y: bounds.y - offset.y,
                        ..bounds
                    };
                    assert_inside(field, viewport, "accent regression name field");
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        &[iced::Event::Window(iced::window::Event::RedrawRequested(
                            std::time::Instant::now(),
                        ))],
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert!(
                        messages.is_empty(),
                        "focus redraw cannot start application work"
                    );
                    ui.draw(
                        &mut renderer,
                        &actual_theme,
                        &renderer::Style {
                            text_color: actual_theme.palette().text,
                        },
                        mouse::Cursor::Unavailable,
                    );
                    let physical = Size::new(520, 480);
                    let pixels =
                        renderer.screenshot(physical, 1.0, actual_theme.palette().background);
                    // Retain the actual failing frame before checking its sampled pixels.
                    if let Some(directory) = &capture_directory {
                        let path = directory.join(format!(
                            "ssh-create-{label}-filled-{focus_label}-520x480-1x.rgba"
                        ));
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(path)
                            .expect("accent capture path must be fresh and owned by this run")
                            .write_all(&pixels)
                            .expect("write the actual offscreen RGBA pixels");
                    }
                    assert_eq!(pixels.len(), 520 * 480 * 4);
                    let focused_style = focused_input_style(
                        &actual_theme,
                        text_input::Status::Focused { is_hovered: false },
                    );
                    assert_eq!(
                        focused_style.border.width, 2.0,
                        "this fixture exercises the 2px fallback"
                    );
                    assert_eq!(
                        focused_style.border.color.a, 1.0,
                        "the focused stroke is opaque"
                    );
                    let iced::Background::Color(fill) = focused_style.background else {
                        panic!("the name field fixture requires a solid fill");
                    };
                    assert_eq!(fill.a, 1.0, "the name field fill is opaque");
                    let x = (field.x + field.width / 2.0).round() as u32;
                    let top = field.y.round() as u32;
                    // Tiny-skia keeps fractional bounds. Select a whole pixel
                    // inside the 2px stroke, not its antialiased inner edge.
                    let edge_y = *sampled_edge_y.get_or_insert(field.y.ceil() as u32);
                    assert_eq!(
                        edge_y,
                        field.y.ceil() as u32,
                        "focus must not move the sampled edge"
                    );
                    assert!(
                        edge_y as f32 >= field.y
                            && edge_y as f32 + 1.0 <= field.y + focused_style.border.width,
                        "the full sampled pixel must fit inside the focused stroke: field={field:?}, edge_y={edge_y}"
                    );
                    assert!(top >= 3 && top + 5 < physical.height && x < physical.width);
                    let pixel = |y: u32| {
                        let start = ((y * physical.width + x) * 4) as usize;
                        let rgba = &pixels[start..start + 4];
                        assert_eq!(rgba[3], 255, "the measured boundary is opaque");
                        Color::from_rgb8(rgba[0], rgba[1], rgba[2])
                    };
                    // Center of the straight top edge, away from rounded corners,
                    // with unpainted samples on the two adjacent surfaces.
                    let edge = pixel(edge_y);
                    let inside = pixel(top + 5);
                    let outside = pixel(top - 3);
                    let style_status = if is_focused {
                        text_input::Status::Focused { is_hovered: false }
                    } else {
                        text_input::Status::Active
                    };
                    // This is the production style callback for the observed focus
                    // and unavailable cursor, not a replacement paint or sample.
                    let actual_style = focused_input_style(&actual_theme, style_status);
                    let rgb = |color: Color| {
                        [color.r, color.g, color.b].map(|value| (value * 255.0).round() as u8)
                    };
                    let diagnostic = format!(
                        "label={label}, dark={dark}, focused={is_focused}, field={field:?},                          top={top}, edge_y={edge_y}, x={x}, style_status={style_status:?},                          border_width={}, border_color={:?}, edge_rgb={:?},                          inside_rgb={:?}, outside_rgb={:?}, edge_inside_ratio={},                          edge_outside_ratio={}",
                        actual_style.border.width,
                        actual_style.border.color,
                        rgb(edge),
                        rgb(inside),
                        rgb(outside),
                        quantized_text_contrast(edge, inside),
                        quantized_text_contrast(edge, outside),
                    );
                    if is_focused {
                        assert!(quantized_text_contrast(edge, inside) >= 3.0, "{diagnostic}");
                        assert!(
                            quantized_text_contrast(edge, outside) >= 3.0,
                            "{diagnostic}"
                        );
                        focused_edge = Some(edge);
                    } else {
                        let prior =
                            focused_edge.expect("focused frame precedes the unfocused frame");
                        assert!(
                            quantized_text_contrast(prior, edge) >= 3.0,
                            "{diagnostic}, prior_rgb={:?}, focus_change_ratio={}",
                            rgb(prior),
                            quantized_text_contrast(prior, edge),
                        );
                    }
                }
                drop(ui);
                assert!(state.creating && !state.busy && !state.refreshing);
                assert!(state.hosts.is_empty() && state.services.is_empty());
                assert!(state.selected_groups.is_empty() && state.name_error.is_none());
                assert_eq!(state.name, "Project shell");
                assert_eq!(state.draft_owner, owner);
                assert_eq!(state.draft_service_id, draft);
                assert_eq!(state.accent, accent);
            }
        }

        #[test]
        fn publication_warning_keeps_remote_terminal_control_visible_and_enabled() {
            #[derive(Default)]
            struct Probe {
                text: Vec<(String, Rectangle)>,
                controls: Vec<(Id, Rectangle)>,
            }
            impl Operation for Probe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                    self.text.push((value.to_owned(), bounds));
                }
                fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                    if let Some(id) = id {
                        self.controls.push((id.clone(), bounds));
                    }
                }
            }

            let mut renderer = renderer();
            for (warning, local_state) in [
                (
                    "Could not publish shells: tunnel registration limit reached",
                    false,
                ),
                (
                    "Could not check local shells: tunnel list response exceeds IPC list budget. Retrying…",
                    true,
                ),
            ] {
                for width in [520.0, 1080.0] {
                    for dark in [false, true] {
                        let size = Size::new(width, 480.0);
                        let (mut state, _) = boot();
                        state.width = width;
                        state.dark = dark;
                        let remote = host("publication-warning-remote", "Available remote shell");
                        let key = host_key(&remote);
                        let mut data = loaded();
                        let owner = data.owner.clone().unwrap();
                        data.hosts.push(remote);
                        data.restored_services = false;
                        data.retry_local_host = true;
                        data.publication_notices = if local_state {
                            PublicationNoticeUpdate {
                                report: None,
                                local_state: LocalStateNotice::Failed(warning.to_owned()),
                            }
                        } else {
                            PublicationNoticeUpdate {
                                report: Some(vec![warning.to_owned()]),
                                local_state: LocalStateNotice::Unobserved,
                            }
                        };
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        drop(update(&mut state, Message::Select(key.clone())));
                        assert!(state.online && state.restore_pending && !state.busy);

                        let cache = settle_feedback(
                            &mut state,
                            size,
                            iced_runtime::user_interface::Cache::default(),
                            &mut renderer,
                        );
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        let mut probe = Probe::default();
                        ui.operate(&renderer, &mut probe);
                        let warnings: Vec<_> = probe
                            .text
                            .iter()
                            .filter(|(value, _)| value == warning)
                            .collect();
                        assert_eq!(warnings.len(), 1, "one publication warning");
                        assert!(
                            probe
                                .text
                                .iter()
                                .any(|(value, _)| value == "Centeral ready"),
                            "discovery remains available despite the publication warning"
                        );
                        assert!(
                            !probe.text.iter().any(|(value, _)| {
                                matches!(
                                    value.as_str(),
                                    "Centeral offline" | "Remote shells unavailable"
                                )
                            }),
                            "a local publication failure must not show remote unavailability"
                        );

                        let id = Id::from(format!("centeralssh-control-5:{key:?}"));
                        let targets: Vec<_> = probe
                            .controls
                            .iter()
                            .filter(|(target, _)| target == &id)
                            .collect();
                        assert_eq!(targets.len(), 1, "one remote terminal action");
                        let labels: Vec<_> = probe
                            .text
                            .iter()
                            .filter(|(value, _)| value == "Open terminal")
                            .collect();
                        assert_eq!(labels.len(), 1);
                        assert!(
                            targets[0].1.contains(labels[0].1.center()),
                            "the reachable control owns the terminal label"
                        );
                        for bounds in [warnings[0].1, targets[0].1] {
                            assert!(bounds.width > 0.0 && bounds.height > 0.0);
                            assert!(
                                bounds.x >= -0.5
                                    && bounds.y >= -0.5
                                    && bounds.x + bounds.width <= size.width + 0.5
                                    && bounds.y + bounds.height <= size.height + 0.5,
                                "warning and terminal action stay in the window: {bounds:?}, width={width}"
                            );
                        }
                        apply(&mut ui, &renderer, keyboard::focus(id.clone()));
                        assert_eq!(focused(&mut ui, &renderer), [id]);
                        let actions = enter(&mut ui, &mut renderer);
                        assert!(
                            matches!(
                                actions.as_slice(),
                                [Message::Connect(actual_key, actual_owner)]
                                    if actual_key == &key && actual_owner == &owner
                            ),
                            "Enter must emit the exact available remote target: {actions:?}"
                        );
                        // This is the existing CPU widget/layout harness. The emitted
                        // connection is not dispatched, and no native window is opened.
                    }
                }
            }
        }

        #[test]
        fn initial_load_feedback_waits_for_observation_and_does_not_return_on_refresh() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for failure in [false, true] {
                    let (mut state, _) = boot();
                    drop(update(&mut state, Message::Resized(width)));
                    // A refresh while the first load is pending must not end it.
                    assert_eq!(update(&mut state, Message::Refresh).units(), 0);
                    assert!(state.initial_loading && state.busy && !state.refreshing);
                    let pending = visible_text(&state, &mut renderer);
                    for message in [
                        "Checking Centeral…",
                        "Loading saved shells…",
                        "Loading remote shells…",
                    ] {
                        assert!(pending.iter().any(|text| text == message), "{message}");
                    }
                    for message in [
                        "Centeral offline",
                        "Nothing exposed",
                        "No remote shells",
                        "Remote shells unavailable",
                    ] {
                        assert!(!pending.iter().any(|text| text == message), "{message}");
                    }

                    let result = if failure {
                        Err(
                            LoadFailure::from("Provider unavailable during initial load")
                                .with_services(&[]),
                        )
                    } else {
                        Ok(loaded())
                    };
                    drop(update(&mut state, Message::Loaded(result)));
                    assert!(!state.initial_loading && !state.busy);
                    let observed = visible_text(&state, &mut renderer);
                    let connection = if failure {
                        "Centeral offline"
                    } else {
                        "Centeral ready"
                    };
                    let (remote_status, absent_remote_status) = if failure {
                        ("Remote shells unavailable", "No remote shells")
                    } else {
                        ("No remote shells", "Remote shells unavailable")
                    };
                    for message in [connection, "Nothing exposed", remote_status] {
                        assert!(observed.iter().any(|text| text == message), "{message}");
                    }
                    if failure {
                        assert!(
                            observed
                                .iter()
                                .any(|text| text == "Provider unavailable during initial load")
                        );
                        assert!(
                            observed
                                .iter()
                                .any(|text| text == "Open Centeral and sign in, then Refresh.")
                        );
                    }
                    let prior_error = state.refresh_error.clone();
                    drop(update(&mut state, Message::Refresh));
                    assert!(!state.initial_loading && state.busy && state.refreshing);
                    assert_eq!(state.refresh_error, prior_error);
                    let refreshing = visible_text(&state, &mut renderer);
                    assert!(refreshing.iter().any(|text| text == connection));
                    for messages in [&observed, &refreshing] {
                        assert!(messages.iter().any(|text| text == remote_status));
                        for message in [
                            "Checking Centeral…",
                            "Loading saved shells…",
                            "Loading remote shells…",
                            absent_remote_status,
                        ] {
                            assert!(!messages.iter().any(|text| text == message), "{message}");
                        }
                    }

                    drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                    let recovered = visible_text(&state, &mut renderer);
                    assert!(recovered.iter().any(|text| text == "No remote shells"));
                    assert!(
                        !recovered
                            .iter()
                            .any(|text| text == "Remote shells unavailable")
                    );

                    let mut available = loaded();
                    available
                        .hosts
                        .push(host("cached", "Retained remote shell"));
                    drop(update(&mut state, Message::Loaded(Ok(available))));
                    drop(update(&mut state, Message::Refresh));
                    drop(update(
                        &mut state,
                        Message::Loaded(Err("Provider unavailable after discovery".into())),
                    ));
                    let cached = visible_text(&state, &mut renderer);
                    assert!(cached.iter().any(|text| text == "Retained remote shell"));
                    for message in ["No remote shells", "Remote shells unavailable"] {
                        assert!(!cached.iter().any(|text| text == message), "{message}");
                    }
                }
            }
        }

        #[test]
        fn local_saved_shells_require_a_known_snapshot_for_empty_feedback() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for initial in [
                    "unknown",
                    "known-empty",
                    "known-populated",
                    "partial-empty",
                    "partial-populated",
                ] {
                    let (mut state, _) = boot();
                    state.width = width;
                    let mut data = loaded();
                    if initial.ends_with("populated") {
                        data.services.push(ServiceConfig {
                            terminal_protocol: None,
                            id: "retained-local".into(),
                            name: "Retained saved shell".into(),
                            host: "127.0.0.1".into(),
                            port: 1234,
                            group_ids: vec![],
                            enabled: true,
                            owner: data.owner.clone(),
                        });
                    }
                    if initial.starts_with("known") {
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                    } else if initial.starts_with("partial") {
                        // Local configuration succeeded before remote discovery failed.
                        drop(update(
                            &mut state,
                            Message::Loaded(Err(LoadFailure::from("Could not discover shells")
                                .with_services(&data.services))),
                        ));
                    }
                    let known = initial != "unknown";
                    let retained = state.services.clone();
                    assert_eq!(state.services_known, known);
                    if known {
                        drop(update(&mut state, Message::Refresh));
                    }
                    let error = "Could not read saved shells: configuration unavailable";
                    drop(update(
                        &mut state,
                        Message::Loaded(Err(LoadFailure::from(error))),
                    ));
                    assert!(!state.initial_loading && !state.busy);
                    assert_eq!(state.services_known, known);
                    assert_eq!(state.services, retained);
                    assert_eq!(state.refresh_error.as_deref(), Some(error));
                    let expected = if !known {
                        "Saved shells unavailable"
                    } else if retained.is_empty() {
                        "Nothing exposed"
                    } else {
                        "Retained saved shell"
                    };
                    let observed = visible_text(&state, &mut renderer);
                    assert!(observed.iter().any(|text| text == expected));
                    assert!(observed.iter().any(|text| text == error));
                    for other in [
                        "Loading saved shells…",
                        "Saved shells unavailable",
                        "Nothing exposed",
                        "Retained saved shell",
                    ] {
                        if other != expected {
                            assert!(
                                !observed.iter().any(|text| text == other),
                                "{initial}: {other}"
                            );
                        }
                    }

                    // Exercise the real keyboard recovery control, but never poll
                    // its service task: this regression performs no filesystem/network work.
                    let mut ui = Ui::build(
                        view(&state),
                        Size::new(width, 480.0),
                        Default::default(),
                        &mut renderer,
                    );
                    apply(
                        &mut ui,
                        &renderer,
                        keyboard::focus("centeralssh-control-0:"),
                    );
                    let messages = enter(&mut ui, &mut renderer);
                    assert!(matches!(messages.as_slice(), [Message::Refresh]));
                    drop(ui);
                    drop(update(&mut state, messages.into_iter().next().unwrap()));
                    assert!(state.busy && state.refreshing);
                    assert_eq!(state.refresh_error.as_deref(), Some(error));
                    assert!(
                        visible_text(&state, &mut renderer)
                            .iter()
                            .any(|text| text == expected)
                    );

                    drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                    assert!(state.services_known && state.services.is_empty());
                    assert!(state.online && !state.busy && state.refresh_error.is_none());
                    let recovered = visible_text(&state, &mut renderer);
                    assert!(recovered.iter().any(|text| text == "Nothing exposed"));
                    for message in [error, "Saved shells unavailable", "Retained saved shell"] {
                        assert!(!recovered.iter().any(|text| text == message));
                    }
                }
            }
        }

        #[test]
        fn saved_shell_owner_labels_distinguish_unavailable_from_mismatched_accounts() {
            fn assert_label(state: &State, renderer: &mut iced::Renderer, expected: &str) {
                let messages = visible_text(state, renderer);
                for label in [
                    "Removal pending · retry to confirm",
                    "Account confirmation required",
                    "Current account or device unavailable",
                    "Saved for another account or device",
                    "Command shell · no terminal job control",
                ] {
                    assert_eq!(
                        messages.iter().any(|text| text == label),
                        label == expected,
                        "{label}; expected {expected}",
                    );
                }
            }

            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for case in [
                    "matching",
                    "other-account",
                    "other-device",
                    "unconfirmed",
                    "removal-pending",
                    "unconfirmed-removal",
                ] {
                    let (mut state, _) = boot();
                    state.width = width;
                    let mut data = loaded();
                    let mut owner = data.owner.clone();
                    match case {
                        "other-account" => {
                            owner.as_mut().unwrap().account_id = "other-account".into()
                        }
                        "other-device" => owner.as_mut().unwrap().device_id = "other-device".into(),
                        "unconfirmed" | "unconfirmed-removal" => owner = None,
                        _ => {}
                    }
                    let service = ServiceConfig {
                        terminal_protocol: None,
                        id: "retained-local".into(),
                        name: "Retained saved shell".into(),
                        host: "127.0.0.1".into(),
                        port: 1234,
                        group_ids: vec![],
                        enabled: !matches!(case, "removal-pending" | "unconfirmed-removal"),
                        owner,
                    };
                    let online_label = if !service.enabled {
                        "Removal pending · retry to confirm"
                    } else if service.owner.is_none() {
                        "Account confirmation required"
                    } else if case.starts_with("other-") {
                        "Saved for another account or device"
                    } else {
                        "Command shell · no terminal job control"
                    };
                    let offline_label = if service.enabled && service.owner.is_some() {
                        "Current account or device unavailable"
                    } else {
                        online_label
                    };
                    data.services.push(service);
                    drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                    assert!(state.online);
                    assert_eq!(state.current_owner, data.owner);
                    assert_label(&state, &mut renderer, online_label);

                    drop(update(&mut state, Message::Refresh));
                    let error = "Could not read the current Provider account";
                    let failure = LoadFailure::from(error).with_services(&data.services);
                    assert!(failure.owner.is_none() && !failure.local_host_failure);
                    drop(update(&mut state, Message::Loaded(Err(failure))));
                    assert!(!state.online && !state.busy && state.current_owner.is_none());
                    assert!(state.services_known);
                    assert_eq!(state.services, data.services);
                    assert_eq!(state.refresh_error.as_deref(), Some(error));
                    assert_label(&state, &mut renderer, offline_label);
                    assert!(
                        visible_text(&state, &mut renderer)
                            .iter()
                            .any(|text| text == error)
                    );

                    // Recovery observes the same saved service and current owner;
                    // only the availability label changes across the failed lookup.
                    drop(update(&mut state, Message::Refresh));
                    drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                    assert!(state.online && !state.busy && state.refresh_error.is_none());
                    assert_eq!(state.current_owner, data.owner);
                    assert_eq!(state.services, data.services);
                    assert_label(&state, &mut renderer, online_label);
                }
            }
        }

        #[test]
        fn failed_exposure_restores_the_current_draft_input_after_real_busy_rebuild() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for origin in ["shell-name", "centeralssh-control-7:"] {
                    for local_failure in [false, true] {
                        let (mut state, _) = boot();
                        state.width = width;
                        let mut data = loaded();
                        data.hosts.push(host("remote", "Retained remote shell"));
                        let selected = host_key(&data.hosts[0]);
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        drop(update(&mut state, Message::Select(selected.clone())));
                        drop(update(&mut state, Message::Add));
                        drop(update(&mut state, Message::Name("Retry this shell".into())));
                        state.selected_groups.insert("retained-group".into());
                        let draft = state.draft_service_id.clone();
                        let owner = state.draft_owner.clone();
                        let groups = state.selected_groups.clone();
                        let size = Size::new(width, 480.0);
                        let mut ui =
                            Ui::build(view(&state), size, Default::default(), &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(origin));
                        let messages = enter(&mut ui, &mut renderer);
                        assert!(matches!(messages.as_slice(), [Message::Save]));
                        let cache = ui.into_cache();
                        drop(update(&mut state, messages.into_iter().next().unwrap()));
                        assert!(state.busy && state.creating && !state.refreshing);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        assert!(focused(&mut ui, &renderer).is_empty());
                        assert!(enter(&mut ui, &mut renderer).is_empty());
                        let cache = ui.into_cache();
                        let mut failure = LoadFailure::from("Retryable publication failure");
                        if local_failure {
                            failure = failure.with_local_host_failure();
                        }
                        let task = update(&mut state, Message::Saved(Err(failure)));
                        assert!(state.creating && !state.busy && !state.refreshing);
                        assert_eq!(state.draft_service_id, draft);
                        assert_eq!(state.draft_owner, owner);
                        assert_eq!(state.selected_groups, groups);
                        assert_eq!(state.selected.as_ref(), Some(&selected));
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        // Apply only the completion's real task; do not assign focus in the test.
                        apply(&mut ui, &renderer, task);
                        assert_eq!(focused(&mut ui, &renderer), [Id::new("shell-name")]);
                        let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                            key: keys::Key::Character("x".into()),
                            modified_key: keys::Key::Character("x".into()),
                            physical_key: key::Physical::Code(key::Code::KeyX),
                            location: keys::Location::Standard,
                            modifiers: keys::Modifiers::empty(),
                            text: Some("x".into()),
                            repeat: false,
                        });
                        let mut messages = Vec::new();
                        let _ = ui.update(
                            &[event],
                            mouse::Cursor::Unavailable,
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut messages,
                        );
                        assert!(
                            matches!(messages.as_slice(), [Message::Name(name)] if name.contains('x'))
                        );
                        if local_failure {
                            assert!(matches!(
                                enter(&mut ui, &mut renderer).as_slice(),
                                [Message::Save]
                            ));
                        } else {
                            assert!(
                                enter(&mut ui, &mut renderer).is_empty(),
                                "offline input must not submit"
                            );
                        }
                    }
                }
            }
            // A closed/inactive form or a pending close must not receive recovery focus.
            for mode in ["inactive", "not-busy", "refreshing", "closing"] {
                let (mut state, _) = boot();
                drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                drop(update(&mut state, Message::Add));
                drop(update(
                    &mut state,
                    Message::Name("Owned retry draft".into()),
                ));
                drop(update(&mut state, Message::Save));
                assert!(state.busy && state.creating && !state.refreshing);
                match mode {
                    "inactive" => state.creating = false,
                    "not-busy" => state.busy = false,
                    "refreshing" => state.refreshing = true,
                    "closing" => state.close_requested = Some(iced::window::Id::unique()),
                    _ => unreachable!(),
                }
                let task = update_message(
                    &mut state,
                    Message::Saved(Err("late failure".into())),
                    |_, _| panic!("a save completion cannot open a terminal"),
                );
                assert_eq!(task.units(), 0, "{mode}");
            }
        }

        #[test]
        fn terminal_launch_failure_preserves_retry_focus_through_busy_rebuild() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for move_focus in [false, true] {
                    for success in [false, true] {
                        let (mut state, _) = boot();
                        state.width = width;
                        let remote = host("remote", "Retry this terminal");
                        let target = host_key(&remote);
                        let mut data = loaded();
                        data.hosts.push(remote.clone());
                        let owner = data.owner.clone().unwrap();
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        drop(update(&mut state, Message::Select(target.clone())));
                        // Overflowing feedback remains navigable during a launch.
                        state.notice = Some("A previous terminal was opened.\n".repeat(32));
                        let id = format!("centeralssh-control-5:{target:?}");
                        let size = Size::new(width, 480.0);
                        let cache = feedback_fixture_at_midpoint(&mut state, size, &mut renderer);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(id.clone()));
                        let messages = enter(&mut ui, &mut renderer);
                        assert!(
                            matches!(messages.as_slice(), [Message::Connect(key, observed)]
                            if key == &target && observed == &owner)
                        );
                        let cache = ui.into_cache();
                        let mut launches = 0;
                        drop(update_with_connect(
                            &mut state,
                            messages.into_iter().next().unwrap(),
                            |request, number| {
                                launches += 1;
                                assert_eq!(number, 1);
                                assert_eq!(host_key(&request.host), target);
                                assert_eq!(request.owner, owner);
                                Task::none()
                            },
                        ));
                        assert_eq!(launches, 1);
                        assert!(state.busy && !state.refreshing);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        assert_eq!(focused(&mut ui, &renderer), [Id::from(id.clone())]);
                        assert!(enter(&mut ui, &mut renderer).is_empty());
                        let cache = ui.into_cache();
                        let stale = update_with_connect(
                            &mut state,
                            Message::Connected {
                                request: 0,
                                result: Err("stale".into()),
                            },
                            |_, _| panic!("completion cannot launch a terminal"),
                        );
                        assert_eq!(stale.units(), 0);
                        assert!(state.busy);
                        assert_eq!(
                            state.pending_terminal.as_ref(),
                            Some(&(target.clone(), owner.clone()))
                        );
                        let navigation = if move_focus {
                            let tab = iced::Event::Keyboard(keys::Event::KeyPressed {
                                key: keys::Key::Named(key::Named::Tab),
                                modified_key: keys::Key::Named(key::Named::Tab),
                                physical_key: key::Physical::Code(key::Code::Tab),
                                location: keys::Location::Standard,
                                modifiers: keys::Modifiers::empty(),
                                text: None,
                                repeat: false,
                            });
                            let message = key_event(
                                tab,
                                iced::event::Status::Ignored,
                                iced::window::Id::unique(),
                            )
                            .unwrap();
                            assert!(matches!(message, Message::MoveFocus(false)));
                            update(&mut state, message)
                        } else {
                            Task::none()
                        };
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, navigation);
                        let expected = if move_focus {
                            Id::new(FEEDBACK_UP_ID)
                        } else {
                            Id::from(id.clone())
                        };
                        assert_eq!(focused(&mut ui, &renderer), std::slice::from_ref(&expected));
                        let cache = ui.into_cache();
                        let completion = update_with_connect(
                            &mut state,
                            Message::Connected {
                                request: 1,
                                result: if success {
                                    Ok("Opened terminal".into())
                                } else {
                                    Err("Terminal launch denied".into())
                                },
                            },
                            |_, _| panic!("completion cannot launch a terminal"),
                        );
                        assert_eq!(completion.units(), 0, "completion must not steal focus");
                        assert!(!state.busy && state.pending_terminal.is_none());
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, completion);
                        let cache = ui.into_cache();
                        let cache = settle_feedback(&mut state, size, cache, &mut renderer);
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        if move_focus {
                            assert!(
                                focused(&mut ui, &renderer).is_empty(),
                                "collapsed feedback must not retain invisible focus"
                            );
                        } else {
                            assert_eq!(focused(&mut ui, &renderer), [expected]);
                        }
                        let (messages, statuses) = enter_with_status(&mut ui, &mut renderer);
                        if move_focus {
                            assert!(messages.is_empty(), "collapsed feedback cannot activate");
                            assert_eq!(statuses, [iced::event::Status::Ignored]);
                            let cache = ui.into_cache();
                            // This is the ordinary Tab route verified above.
                            let navigation = update(&mut state, Message::MoveFocus(false));
                            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                            apply(&mut ui, &renderer, navigation);
                            let recovered = focused(&mut ui, &renderer);
                            assert_eq!(recovered.len(), 1, "Tab returns to a visible control");
                            assert!(!recovered.contains(&Id::new(FEEDBACK_UP_ID)));
                            assert!(!recovered.contains(&Id::new(FEEDBACK_DOWN_ID)));
                        } else {
                            assert!(
                                matches!(messages.as_slice(), [Message::Connect(key, observed)]
                                if key == &target && observed == &owner)
                            );
                            drop(ui);
                            drop(update_with_connect(
                                &mut state,
                                messages.into_iter().next().unwrap(),
                                |request, number| {
                                    launches += 1;
                                    assert_eq!(number, 2);
                                    assert_eq!(host_key(&request.host), target);
                                    assert_eq!(request.owner, owner);
                                    Task::none()
                                },
                            ));
                            assert_eq!(launches, 2);
                        }
                    }
                }
            }
        }

        #[test]
        fn pending_terminal_focus_is_discarded_when_its_origin_changes() {
            let mut renderer = renderer();
            for mode in [
                "account",
                "device",
                "unknown-owner",
                "selection",
                "removed",
                "draft",
                "review",
                "closing",
                "shutdown",
                "shutdown-pending",
                "shutdown-failed",
            ] {
                let (mut state, _) = boot();
                let remote = host("remote", "Original terminal");
                let target = host_key(&remote);
                let mut data = loaded();
                data.hosts = vec![remote, host("other", "Other terminal")];
                let owner = data.owner.clone().unwrap();
                drop(update(&mut state, Message::Loaded(Ok(data))));
                drop(update(&mut state, Message::Select(target.clone())));
                let id = Id::from(format!("centeralssh-control-5:{target:?}"));
                let size = Size::new(1080.0, 480.0);
                let mut ui = Ui::build(view(&state), size, Default::default(), &mut renderer);
                apply(&mut ui, &renderer, keyboard::focus(id.clone()));
                let cache = ui.into_cache();
                drop(update_with_connect(
                    &mut state,
                    Message::Connect(target, owner.clone()),
                    |_, _| Task::none(),
                ));
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                assert_eq!(focused(&mut ui, &renderer), std::slice::from_ref(&id));
                let cache = ui.into_cache();
                match mode {
                    "account" => {
                        state.current_owner.as_mut().unwrap().account_id = "other-account".into()
                    }
                    "device" => {
                        state.current_owner.as_mut().unwrap().device_id = "other-device".into()
                    }
                    "unknown-owner" => state.current_owner = None,
                    "selection" => state.selected = Some(host_key(&state.hosts[1])),
                    "removed" => {
                        state.hosts.remove(0);
                    }
                    "draft" => {
                        state.creating = true;
                        state.name = "Retained draft".into();
                    }
                    "review" => {
                        state.account_confirmation = Some(AccountConfirmation {
                            service: ServiceConfig {
                                terminal_protocol: None,
                                id: "saved".into(),
                                name: "Saved shell".into(),
                                host: "127.0.0.1".into(),
                                port: 22,
                                group_ids: vec![],
                                enabled: true,
                                owner: None,
                            },
                            owner,
                        })
                    }
                    "closing" => {
                        drop(update_with_effects(
                            &mut state,
                            Message::WindowCloseRequested(iced::window::Id::unique()),
                            |_, _| Task::none(),
                            Task::none,
                        ));
                    }
                    "shutdown" => state.shutdown_started = true,
                    "shutdown-pending" => {
                        state.shutdown_pending = Some("Pending registration".into())
                    }
                    "shutdown-failed" => state.shutdown_failed = Some("Unconfirmed cleanup".into()),
                    _ => unreachable!(),
                }
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                assert!(!focused(&mut ui, &renderer).contains(&id), "{mode}");
                let cache = ui.into_cache();
                let completion = update_with_effects(
                    &mut state,
                    Message::Connected {
                        request: 1,
                        result: Err("Terminal launch denied".into()),
                    },
                    |_, _| panic!("completion cannot launch a terminal"),
                    Task::none,
                );
                assert_eq!(completion.units(), 0, "{mode}");
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                apply(&mut ui, &renderer, completion);
                assert!(!focused(&mut ui, &renderer).contains(&id), "{mode}");
                assert!(
                    !enter(&mut ui, &mut renderer)
                        .iter()
                        .any(|message| matches!(message, Message::Connect(_, _))),
                    "{mode}"
                );
                if mode == "draft" {
                    assert_eq!(state.name, "Retained draft");
                }
            }
        }

        #[test]
        fn host_focus_survives_discovery_reorder_without_retargeting_or_stealing_focus() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for change in [
                    "insert",
                    "swap",
                    "remove",
                    "account",
                    "device",
                    "duplicate",
                    "deduplicate",
                ] {
                    for header_focus in [false, true] {
                        let (mut state, _) = boot();
                        state.width = width;
                        let a = host("a", "A");
                        let b = host("b", "B");
                        let target = host_key(&a);
                        let id = if header_focus {
                            "centeralssh-control-1:".to_owned()
                        } else {
                            format!("centeralssh-control-3:{target:?}")
                        };
                        let mut data = loaded();
                        data.hosts = vec![a.clone(), b.clone()];
                        if change == "deduplicate" {
                            data.hosts.insert(0, a.clone());
                        }
                        drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                        let size = Size::new(width, 480.0);
                        let mut ui =
                            Ui::build(view(&state), size, Default::default(), &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(id.clone()));
                        let cache = ui.into_cache();
                        drop(update(&mut state, Message::Refresh));
                        let cache =
                            Ui::build(view(&state), size, cache, &mut renderer).into_cache();
                        data.hosts = vec![a.clone(), b.clone()];
                        match change {
                            "insert" => data.hosts.insert(0, host("earlier", "Earlier")),
                            "swap" => data.hosts.swap(0, 1),
                            "remove" => {
                                data.hosts.remove(0);
                            }
                            "account" => data.hosts[0].account_id = "different-account".into(),
                            "device" => data.hosts[0].device_id = "different-device".into(),
                            "duplicate" => data.hosts.insert(0, a.clone()),
                            _ => {}
                        }
                        let task = update(&mut state, Message::Loaded(Ok(data)));
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, task);
                        let messages = enter(&mut ui, &mut renderer);
                        if header_focus || matches!(change, "insert" | "swap") {
                            assert_eq!(
                                focused(&mut ui, &renderer),
                                [Id::from(id.clone())],
                                "{change}/{width}"
                            );
                            if header_focus {
                                assert!(matches!(messages.as_slice(), [Message::Add]));
                            } else {
                                assert!(
                                    matches!(messages.as_slice(), [Message::Select(key)] if key == &target)
                                );
                                let cache = ui.into_cache();
                                let mut restored = loaded();
                                restored.hosts = vec![a, b];
                                let task = update(&mut state, Message::Loaded(Ok(restored)));
                                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                                apply(&mut ui, &renderer, task);
                                assert_eq!(focused(&mut ui, &renderer), [Id::from(id)]);
                                assert!(
                                    matches!(enter(&mut ui, &mut renderer).as_slice(), [Message::Select(key)] if key == &target)
                                );
                            }
                        } else {
                            assert!(focused(&mut ui, &renderer).is_empty(), "{change}/{width}");
                            assert!(messages.is_empty(), "{change}/{width}: {messages:?}");
                        }
                    }
                }
            }
        }

        #[test]
        fn cancel_and_escape_restore_enabled_origins_after_rebuilding_the_destination() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for review in [false, true] {
                    for mode in [
                        "idle",
                        "refresh",
                        "offline",
                        "removed",
                        "changed-owner",
                        "owned",
                    ] {
                        for escape in [false, true] {
                            let (mut state, _) = boot();
                            state.width = width;
                            let mut data = loaded();
                            data.services.push(ServiceConfig {
                                terminal_protocol: None,
                                id: "legacy".into(),
                                name: "Saved shell".into(),
                                host: "127.0.0.1".into(),
                                port: 1234,
                                group_ids: vec![],
                                enabled: true,
                                owner: None,
                            });
                            let legacy_id = review_account_focus_id(
                                data.services.last().unwrap(),
                                data.owner.as_ref(),
                            );
                            drop(update(&mut state, Message::Loaded(Ok(data))));
                            let start = update(
                                &mut state,
                                if review {
                                    Message::ReviewAccount("legacy".into())
                                } else {
                                    Message::Add
                                },
                            );
                            let size = Size::new(width, 480.0);
                            let mut ui =
                                Ui::build(view(&state), size, Default::default(), &mut renderer);
                            apply(&mut ui, &renderer, start);
                            let cache = ui.into_cache();
                            match mode {
                                "refresh" => drop(update(&mut state, Message::Refresh)),
                                "offline" => {
                                    state.online = false;
                                    state.current_owner = None;
                                }
                                "removed" => state.services.clear(),
                                "changed-owner" => {
                                    state.current_owner.as_mut().unwrap().account_id =
                                        "other".into()
                                }
                                "owned" => {
                                    state.busy = true;
                                    state.refreshing = false;
                                }
                                _ => {}
                            }
                            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                            let cancel = if escape {
                                key_event(
                                    iced::Event::Keyboard(keys::Event::KeyPressed {
                                        key: keys::Key::Named(key::Named::Escape),
                                        modified_key: keys::Key::Named(key::Named::Escape),
                                        physical_key: key::Physical::Code(key::Code::Escape),
                                        location: keys::Location::Standard,
                                        modifiers: keys::Modifiers::empty(),
                                        text: None,
                                        repeat: false,
                                    }),
                                    iced::event::Status::Captured,
                                    iced::window::Id::unique(),
                                )
                                .unwrap()
                            } else {
                                apply(
                                    &mut ui,
                                    &renderer,
                                    keyboard::focus(if review {
                                        "cancel-shell-account"
                                    } else {
                                        "centeralssh-control-6:"
                                    }),
                                );
                                if mode == "owned" {
                                    assert!(enter(&mut ui, &mut renderer).is_empty());
                                    Message::Cancel // A queued Cancel must also be rejected.
                                } else {
                                    let mut messages = enter(&mut ui, &mut renderer);
                                    assert!(matches!(messages.as_slice(), [Message::Cancel]));
                                    messages.pop().unwrap()
                                }
                            };
                            let cache = ui.into_cache();
                            let task = update(&mut state, cancel);
                            if mode == "owned" {
                                assert_eq!(task.units(), 0);
                                assert_eq!(state.account_confirmation.is_some(), review);
                                assert_eq!(state.creating, !review);
                                continue;
                            }
                            assert!(!state.creating && state.account_confirmation.is_none());
                            let expected = if mode == "offline" {
                                "centeralssh-control-0:"
                            } else if review && mode == "idle" {
                                legacy_id.as_str()
                            } else {
                                "centeralssh-control-1:"
                            };
                            let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                            apply(&mut ui, &renderer, task);
                            assert_eq!(
                                focused(&mut ui, &renderer),
                                [Id::from(expected.to_owned())],
                                "{review}/{mode}/{escape}/{width}"
                            );
                            let messages = enter(&mut ui, &mut renderer);
                            match expected {
                                "centeralssh-control-0:" => {
                                    assert!(matches!(messages.as_slice(), [Message::Refresh]))
                                }
                                _ if expected == legacy_id => assert!(
                                    matches!(messages.as_slice(), [Message::ReviewAccount(id)] if id == "legacy")
                                ),
                                _ => assert!(matches!(messages.as_slice(), [Message::Add])),
                            }
                        }
                    }
                }
            }
        }

        #[derive(Default)]
        struct NavigationProbe {
            controls: Vec<Id>,
            focused: Vec<(Id, Rectangle)>,
            scrolls: Vec<(Option<Id>, Rectangle, Rectangle, Vector)>,
        }

        impl Operation for NavigationProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn iced::advanced::widget::operation::Scrollable,
            ) {
                self.scrolls
                    .push((id.cloned(), bounds, content, translation));
            }

            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push(id.clone());
                    if state.is_focused() {
                        self.focused.push((id.clone(), bounds));
                    }
                }
            }
        }

        fn inspect_navigation(ui: &mut Ui<'_>, renderer: &iced::Renderer) -> NavigationProbe {
            let mut probe = NavigationProbe::default();
            ui.operate(renderer, &mut probe);
            probe
        }

        #[test]
        fn group_focus_survives_refresh_without_retargeting_or_stealing_focus() {
            let mut renderer = renderer();
            for width in [520.0, 1080.0] {
                for change in [
                    "unchanged",
                    "insert",
                    "swap",
                    "rename",
                    "remove",
                    "account",
                    "device",
                    "duplicate",
                    "deduplicate",
                ] {
                    for origin in ["group", "name", "header"] {
                        let (mut state, _) = boot();
                        state.width = width;
                        let mut data = loaded();
                        data.groups = (0..12)
                            .map(|index| GroupRecord {
                                id: format!("group-{index}"),
                                name: format!("Group {index}"),
                                members: vec![],
                                resources: vec![],
                                created_at: 0,
                            })
                            .collect();
                        let original = data.groups.clone();
                        if change == "deduplicate" {
                            data.groups.insert(0, original[1].clone());
                        }
                        drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                        drop(update(&mut state, Message::Add));
                        drop(update(&mut state, Message::Name("Retained draft".into())));
                        state.selected_groups.insert("group-1".into());
                        let draft = state.draft_service_id.clone();
                        let owner = state.draft_owner.clone();
                        let selected = state.selected_groups.clone();
                        let id = match origin {
                            "group" => "share-group:group-1",
                            "name" => "shell-name",
                            _ => "centeralssh-control-1:",
                        };
                        let size = Size::new(width, 480.0);
                        let mut ui =
                            Ui::build(view(&state), size, Default::default(), &mut renderer);
                        apply(&mut ui, &renderer, keyboard::focus(id));
                        let cache = ui.into_cache();
                        drop(update(&mut state, Message::Refresh));
                        let cache =
                            Ui::build(view(&state), size, cache, &mut renderer).into_cache();
                        data.groups = original;
                        match change {
                            "insert" => {
                                let mut earlier = data.groups[0].clone();
                                earlier.id = "earlier-group".into();
                                data.groups.insert(0, earlier);
                            }
                            "swap" => data.groups.swap(1, 11),
                            "rename" => {
                                data.groups[0].name = "Earlier shared engineering group ".repeat(8)
                            }
                            "remove" => {
                                data.groups.remove(1);
                            }
                            "account" => {
                                data.owner.as_mut().unwrap().account_id = "other-account".into()
                            }
                            "device" => {
                                data.owner.as_mut().unwrap().device_id = "other-device".into()
                            }
                            "duplicate" => data.groups.insert(0, data.groups[1].clone()),
                            _ => {}
                        }
                        let task = update(&mut state, Message::Loaded(Ok(data)));
                        let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                        if origin == "group" && matches!(change, "swap" | "rename") {
                            let probe = inspect_navigation(&mut ui, &renderer);
                            let (_, viewport, _, translation) = probe
                                .scrolls
                                .iter()
                                .find(|row| {
                                    row.0.as_ref()
                                        == Some(&Id::from(format!("ssh-create-fields:{draft}")))
                                })
                                .unwrap();
                            let bounds = probe.focused[0].1;
                            assert!(
                                bounds.y - translation.y + bounds.height
                                    > viewport.y + viewport.height,
                                "the refresh must really move the retained group below the viewport",
                            );
                        }
                        apply(&mut ui, &renderer, task);
                        let retains_group =
                            matches!(change, "unchanged" | "insert" | "swap" | "rename");
                        if origin != "group" || retains_group {
                            assert_eq!(
                                focused(&mut ui, &renderer),
                                [Id::new(id)],
                                "{change}/{origin}/{width}",
                            );
                            if origin == "group" {
                                let probe = inspect_navigation(&mut ui, &renderer);
                                let (_, viewport, _, translation) = probe
                                    .scrolls
                                    .iter()
                                    .find(|row| {
                                        row.0.as_ref()
                                            == Some(&Id::from(format!("ssh-create-fields:{draft}")))
                                    })
                                    .unwrap();
                                let bounds = probe.focused[0].1;
                                let top = bounds.y - translation.y;
                                assert!(
                                    top >= viewport.y - 0.5
                                        && top + bounds.height
                                            <= viewport.y + viewport.height + 0.5,
                                    "the surviving focused group must remain visible: {change}/{width}",
                                );
                                assert!(
                                    matches!(enter(&mut ui, &mut renderer).as_slice(), [Message::ToggleGroup(group, false)] if group == "group-1"),
                                    "activation must still target the same selected group",
                                );
                            }
                        } else {
                            assert!(focused(&mut ui, &renderer).is_empty(), "{change}/{width}");
                            assert!(enter(&mut ui, &mut renderer).is_empty(), "{change}/{width}");
                        }
                        drop(ui);
                        assert!(state.creating && !state.busy && !state.refreshing);
                        assert_eq!(state.name, "Retained draft");
                        assert_eq!(state.draft_service_id, draft);
                        assert_eq!(state.draft_owner, owner);
                        assert_eq!(state.selected_groups, selected);
                    }
                }
            }
        }

        #[test]
        fn removed_selected_groups_remain_visible_and_can_be_deselected() {
            use iced::advanced::renderer::Headless;
            use std::io::Write as _;

            const REMOVED_ID: &str =
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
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
            .expect("the existing CPU renderer supports widget regressions");
            let capture_directory = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR")
                .map(std::path::PathBuf::from);
            if let Some(directory) = &capture_directory {
                assert!(
                    directory.is_dir(),
                    "capture directory must be pre-created by this run"
                );
            }
            for width in [520.0, 1080.0] {
                for (input, dark) in [
                    ("keyboard", false),
                    ("keyboard", true),
                    ("pointer", true),
                    ("returned-group", true),
                ] {
                    let (mut state, _) = boot();
                    state.width = width;
                    state.dark = dark;
                    state.accent = if dark { Theme::Dark } else { Theme::Light }
                        .palette()
                        .primary;
                    let size = Size::new(width, 480.0);
                    let mut data = loaded();
                    data.groups = ["kept", REMOVED_ID]
                        .into_iter()
                        .map(|id| GroupRecord {
                            id: id.into(),
                            name: if id == REMOVED_ID {
                                "Removed group"
                            } else {
                                "Kept group"
                            }
                            .into(),
                            members: vec![],
                            resources: vec![],
                            created_at: 0,
                        })
                        .collect();
                    drop(update(&mut state, Message::Loaded(Ok(data.clone()))));
                    drop(update(&mut state, Message::Add));
                    drop(update(&mut state, Message::Name("Retained draft".into())));
                    for id in ["kept", REMOVED_ID] {
                        drop(update(&mut state, Message::ToggleGroup(id.into(), true)));
                    }
                    let draft = state.draft_service_id.clone();
                    let owner = state.draft_owner.clone();
                    let mut ui = Ui::build(view(&state), size, Default::default(), &mut renderer);
                    apply(
                        &mut ui,
                        &renderer,
                        keyboard::focus(format!("share-group:{REMOVED_ID}")),
                    );
                    let cache = ui.into_cache();
                    drop(update(&mut state, Message::Refresh));
                    let cache = Ui::build(view(&state), size, cache, &mut renderer).into_cache();
                    let removed = data.groups.pop().unwrap();
                    let task = update(&mut state, Message::Loaded(Ok(data.clone())));
                    let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                    apply(&mut ui, &renderer, task);
                    assert!(focused(&mut ui, &renderer).is_empty());
                    let cache = ui.into_cache();

                    assert!(
                        visible_text(&state, &mut renderer).contains(&format!(
                            "Unavailable group\nGroup ID: {REMOVED_ID}\nUncheck to remove from this draft."
                        )),
                        "the retained selection must be visible, not only stored"
                    );
                    let cache = settle_feedback(&mut state, size, cache, &mut renderer);
                    let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                    apply(&mut ui, &renderer, keyboard::focus("shell-name"));
                    apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                    assert_eq!(focused(&mut ui, &renderer), [Id::from("share-group:kept")]);
                    apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                    assert_eq!(
                        focused(&mut ui, &renderer),
                        [Id::from(format!("unavailable-share-group:{REMOVED_ID}"))],
                    );
                    let probe = inspect_navigation(&mut ui, &renderer);
                    let (_, viewport, _, translation) = probe
                        .scrolls
                        .iter()
                        .find(|row| {
                            row.0.as_ref() == Some(&Id::from(format!("ssh-create-fields:{draft}")))
                        })
                        .unwrap();
                    let bounds = probe.focused[0].1;
                    let visible = Rectangle {
                        x: bounds.x - translation.x,
                        y: bounds.y - translation.y,
                        ..bounds
                    };
                    assert!(visible.y >= viewport.y - 0.5);
                    assert!(visible.y + visible.height <= viewport.y + viewport.height + 0.5);

                    // Two optional new-state captures use the same production font,
                    // redraw lifecycle and exclusive RGBA paths as the minimum suite.
                    if width == 520.0
                        && input == "keyboard"
                        && let Some(directory) = &capture_directory
                    {
                        let actual_theme = theme(&state);
                        let mut messages = Vec::new();
                        let _ = ui.update(
                            &[iced::Event::Window(iced::window::Event::RedrawRequested(
                                std::time::Instant::now(),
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
                        let physical = Size::new(520, 480);
                        let pixels =
                            renderer.screenshot(physical, 1.0, actual_theme.palette().background);
                        assert_eq!(pixels.len(), 520 * 480 * 4);
                        let appearance = if dark { "dark" } else { "light" };
                        let path = directory.join(format!(
                            "ssh-create-{appearance}-unavailable-group-520x480-1x.rgba"
                        ));
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(path)
                            .expect("capture path must be fresh and owned by this run")
                            .write_all(&pixels)
                            .expect("write the actual offscreen RGBA pixels");
                    }

                    let messages = if input == "pointer" {
                        let point = visible.center();
                        assert!(viewport.contains(point));
                        let mut messages = Vec::new();
                        let _ = ui.update(
                            &[
                                iced::Event::Mouse(mouse::Event::ButtonPressed(
                                    mouse::Button::Left,
                                )),
                                iced::Event::Mouse(mouse::Event::ButtonReleased(
                                    mouse::Button::Left,
                                )),
                            ],
                            mouse::Cursor::Available(point),
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut messages,
                        );
                        messages
                    } else if input == "returned-group" {
                        let cache = ui.into_cache();
                        drop(update(&mut state, Message::Refresh));
                        let cache =
                            Ui::build(view(&state), size, cache, &mut renderer).into_cache();
                        data.groups.push(removed);
                        let task = update(&mut state, Message::Loaded(Ok(data)));
                        ui = Ui::build(view(&state), size, cache, &mut renderer);
                        apply(&mut ui, &renderer, task);
                        assert!(focused(&mut ui, &renderer).is_empty());
                        assert!(enter(&mut ui, &mut renderer).is_empty());
                        apply(
                            &mut ui,
                            &renderer,
                            keyboard::focus(format!("share-group:{REMOVED_ID}")),
                        );
                        enter(&mut ui, &mut renderer)
                    } else {
                        enter(&mut ui, &mut renderer)
                    };
                    let cache = ui.into_cache();
                    assert!(matches!(
                        messages.as_slice(),
                        [Message::ToggleGroup(id, false)] if id == REMOVED_ID
                    ));
                    let tasks: Vec<_> = messages
                        .into_iter()
                        .map(|message| update(&mut state, message))
                        .collect();
                    let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                    for task in tasks {
                        apply(&mut ui, &renderer, task);
                    }
                    assert!(
                        !inspect_navigation(&mut ui, &renderer)
                            .controls
                            .contains(&Id::from(format!("unavailable-share-group:{REMOVED_ID}")))
                    );
                    if input == "returned-group" {
                        assert_eq!(
                            focused(&mut ui, &renderer),
                            [Id::from(format!("share-group:{REMOVED_ID}"))]
                        );
                    } else {
                        assert_eq!(
                            focused(&mut ui, &renderer),
                            [Id::from("centeralssh-control-6:")],
                            "explicit removal must retain a safe form focus target"
                        );
                        if width == 520.0
                            && input == "keyboard"
                            && let Some(directory) = &capture_directory
                        {
                            let actual_theme = theme(&state);
                            let mut redraw_messages = Vec::new();
                            let _ = ui.update(
                                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                                    std::time::Instant::now(),
                                ))],
                                mouse::Cursor::Unavailable,
                                &mut renderer,
                                &mut iced::advanced::clipboard::Null,
                                &mut redraw_messages,
                            );
                            assert!(redraw_messages.is_empty());
                            ui.draw(
                                &mut renderer,
                                &actual_theme,
                                &renderer::Style {
                                    text_color: actual_theme.palette().text,
                                },
                                mouse::Cursor::Unavailable,
                            );
                            let pixels = renderer.screenshot(
                                Size::new(520, 480),
                                1.0,
                                actual_theme.palette().background,
                            );
                            assert_eq!(pixels.len(), 520 * 480 * 4);
                            let appearance = if dark { "dark" } else { "light" };
                            let path = directory.join(format!(
                                "ssh-create-{appearance}-unavailable-group-removed-cancel-focus-520x480-1x.rgba"
                            ));
                            std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(path)
                                .expect("post-removal capture path must be fresh")
                                .write_all(&pixels)
                                .expect("write the actual post-removal pixels");
                        }
                        apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                        assert_eq!(
                            focused(&mut ui, &renderer),
                            [Id::from("centeralssh-control-7:")],
                            "Tab after removal must continue through the form actions"
                        );
                    }
                    drop(ui);
                    assert_eq!(state.selected_groups, BTreeSet::from(["kept".into()]));
                    assert_eq!(state.name, "Retained draft");
                    assert_eq!(state.draft_service_id, draft);
                    assert_eq!(state.draft_owner, owner);
                    assert!(state.creating && !state.busy);
                    // Save receives the corrected membership; never execute its
                    // backend future or expose a shell from this widget regression.
                    let save = update(&mut state, Message::Save);
                    assert!(state.busy && save.units() > 0);
                    assert_eq!(state.selected_groups, BTreeSet::from(["kept".into()]));
                    drop(save);
                }
            }
        }

        #[test]
        fn long_valid_local_shell_name_wraps_and_keeps_remove_reachable() {
            use iced::advanced::renderer::Headless;
            use std::io::Write as _;

            struct NameProbe {
                expected: String,
                bounds: Option<Rectangle>,
            }
            impl Operation for NameProbe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                    if value == self.expected {
                        assert!(self.bounds.replace(bounds).is_none());
                    }
                }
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
            let captures = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR")
                .map(std::path::PathBuf::from);
            if let Some(path) = &captures {
                assert!(path.is_dir(), "capture directory must already exist");
            }
            let name = "W".repeat(256);
            assert!(validate_service_name(&name).is_ok());
            let size = Size::new(520.0, 480.0);
            let remove_id = Id::new("centeralssh-control-4:long-name-local");
            let mut layout_failures = Vec::new();
            for dark in [false, true] {
                let (mut state, initial_load) = boot();
                drop(initial_load);
                state.width = size.width;
                state.dark = dark;
                state.accent = if dark { Theme::Dark } else { Theme::Light }
                    .palette()
                    .primary;
                let mut data = loaded();
                data.hosts.clear();
                data.groups.clear();
                data.services = vec![ServiceConfig {
                    terminal_protocol: None,
                    id: "long-name-local".into(),
                    name: name.clone(),
                    host: "127.0.0.1".into(),
                    port: 1234,
                    group_ids: vec![],
                    enabled: true,
                    owner: data.owner.clone(),
                }];
                assert_eq!(update(&mut state, Message::Loaded(Ok(data))).units(), 0);
                let original_services = state.services.clone();
                let original_owner = state.current_owner.clone();
                let cache = settle_feedback(&mut state, size, Default::default(), &mut renderer);
                let actual_theme = theme(&state);
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                let mut probe = NameProbe {
                    expected: name.clone(),
                    bounds: None,
                };
                ui.operate(&renderer, &mut probe);
                let name_bounds = probe
                    .bounds
                    .expect("the complete saved shell name is mounted");
                let control_count = inspect_navigation(&mut ui, &renderer).controls.len();
                let mut reached = false;
                for _ in 0..=control_count {
                    apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                    if focused(&mut ui, &renderer) == [remove_id.clone()] {
                        reached = true;
                        break;
                    }
                }
                assert!(
                    reached,
                    "Tab must reach the exact saved shell Remove control"
                );
                let navigation = inspect_navigation(&mut ui, &renderer);
                let (_, viewport, content, offset) = navigation
                    .scrolls
                    .iter()
                    .find(|entry| entry.0.as_ref() == Some(&Id::new("ssh-local-details")))
                    .expect("actual local-shell scroll viewport");
                let remove = navigation
                    .focused
                    .iter()
                    .find(|entry| entry.0 == remove_id)
                    .expect("the exact Remove control remains focused")
                    .1;
                let visible_remove = Rectangle {
                    x: remove.x - offset.x,
                    y: remove.y - offset.y,
                    ..remove
                };
                assert!(
                    visible_remove.x >= viewport.x - 1.0
                        && visible_remove.y >= viewport.y - 1.0
                        && visible_remove.x + visible_remove.width
                            <= viewport.x + viewport.width + 1.0
                        && visible_remove.y + visible_remove.height
                            <= viewport.y + viewport.height + 1.0,
                    "focused Remove must be revealed: {visible_remove:?}, {viewport:?}"
                );
                let messages = enter(&mut ui, &mut renderer);
                assert!(
                    matches!(messages.as_slice(), [Message::Remove(id)] if id == "long-name-local")
                );
                // Do not dispatch Remove or execute its backend future.
                let mut redraw_messages = Vec::new();
                let _ = ui.update(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut redraw_messages,
                );
                assert!(
                    redraw_messages.is_empty(),
                    "redraw must not start application work"
                );
                ui.draw(
                    &mut renderer,
                    &actual_theme,
                    &renderer::Style {
                        text_color: actual_theme.palette().text,
                    },
                    mouse::Cursor::Unavailable,
                );
                let pixels = renderer.screenshot(
                    Size::new(520, 480),
                    1.0,
                    actual_theme.palette().background,
                );
                assert_eq!(pixels.len(), 520 * 480 * 4);
                let appearance = if dark { "dark" } else { "light" };
                if let Some(path) = &captures {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(
                            path.join(format!("ssh-long-valid-name-{appearance}-520x480-1x.rgba")),
                        )
                        .expect("capture path must be fresh and owned by this run")
                        .write_all(&pixels)
                        .expect("write actual offscreen RGBA pixels");
                }
                eprintln!(
                    "{appearance}: name={name_bounds:?}, viewport={viewport:?}, remove={visible_remove:?}"
                );
                // Exercise a real overflow rail. Logical viewport containment
                // alone permits a floating scrollbar to cover the button edge.
                if content.height <= viewport.height {
                    layout_failures.push(format!(
                        "{appearance}: fixture must overflow its local viewport"
                    ));
                }
                let right_edge = iced::Point::new(
                    visible_remove.x + visible_remove.width - 2.0,
                    visible_remove.y + visible_remove.height / 2.0,
                );
                let mut pointer_messages = Vec::new();
                let _ = ui.update(
                    &[
                        iced::Event::Mouse(mouse::Event::CursorMoved {
                            position: right_edge,
                        }),
                        iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(right_edge),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut pointer_messages,
                );
                if !matches!(pointer_messages.as_slice(), [Message::Remove(id)] if id == "long-name-local")
                {
                    layout_failures.push(format!(
                        "{appearance}: Remove right-edge click at {right_edge:?} emitted {pointer_messages:?}"
                    ));
                }
                // Neither the keyboard nor pointer Remove message is dispatched.
                // A 256-glyph W token cannot fit on one line in this real 520-wide view.
                // Check actual text layout rather than the configured wrapping enum.
                if name_bounds.height < 28.0
                    || name_bounds.x < viewport.x - 1.0
                    || name_bounds.x + name_bounds.width > viewport.x + viewport.width + 1.0
                {
                    layout_failures
                        .push(format!("{appearance}: {name_bounds:?} within {viewport:?}"));
                }
                drop(ui);
                assert_eq!(state.services, original_services);
                assert_eq!(state.current_owner, original_owner);
                assert!(!state.busy && state.selected.is_none() && !state.creating);
            }
            assert!(
                layout_failures.is_empty(),
                "valid 256-byte local shell name must wrap and keep all of Remove reachable: {layout_failures:?}"
            );
        }

        #[test]
        fn long_remote_shell_name_keeps_selection_and_readable_details() {
            use iced::advanced::renderer::Headless;
            use std::io::Write as _;

            #[derive(Clone, Debug)]
            struct ScrollFrame {
                id: Option<Id>,
                viewport: Rectangle,
                content: Rectangle,
                offset: Vector,
            }
            #[derive(Clone, Debug)]
            struct NameLayout {
                bounds: Rectangle,
                scroll: ScrollFrame,
            }
            struct NameProbe<'a> {
                expected: &'a str,
                pending_scroll: Option<ScrollFrame>,
                ancestors: Vec<ScrollFrame>,
                names: Vec<NameLayout>,
            }
            impl Operation for NameProbe<'_> {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    // Match the production CountFocus traversal: a scroll callback
                    // describes the next descendant traversal, not later siblings.
                    let entering = self.pending_scroll.take();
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
                    _: &mut dyn iced::advanced::widget::operation::Scrollable,
                ) {
                    self.pending_scroll = Some(ScrollFrame {
                        id: id.cloned(),
                        viewport,
                        content,
                        offset,
                    });
                }
                fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                    if value == self.expected {
                        self.names.push(NameLayout {
                            bounds,
                            scroll: self
                                .ancestors
                                .last()
                                .expect("name has a scroll ancestor")
                                .clone(),
                        });
                    }
                }
            }
            fn names(
                ui: &mut Ui<'_>,
                renderer: &iced::Renderer,
                expected: &str,
            ) -> Vec<NameLayout> {
                let mut probe = NameProbe {
                    expected,
                    pending_scroll: None,
                    ancestors: Vec::new(),
                    names: Vec::new(),
                };
                ui.operate(renderer, &mut probe);
                probe.names
            }
            fn tab_to(ui: &mut Ui<'_>, renderer: &iced::Renderer, target: &Id) {
                let count = inspect_navigation(ui, renderer).controls.len();
                for _ in 0..=count {
                    apply(ui, renderer, keyboard::focus_cycle(None, false));
                    if focused(ui, renderer) == [target.clone()] {
                        return;
                    }
                }
                panic!("Tab must reach the exact remote control: {target:?}");
            }
            fn capture(
                ui: &mut Ui<'_>,
                renderer: &mut iced::Renderer,
                theme: &Theme,
                captures: Option<&std::path::Path>,
                scene: &str,
                size: Size,
            ) -> Vec<u8> {
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                assert!(
                    messages.is_empty(),
                    "capture redraw must not emit application work"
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
                if let Some(path) = captures {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path.join(format!(
                            "ssh-long-remote-{scene}-light-{}x480-1x.rgba",
                            size.width as u32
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
            .expect("the existing CPU renderer supports minimum-layout tests");
            let captures = std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR")
                .map(std::path::PathBuf::from);
            if let Some(path) = &captures {
                assert!(path.is_dir(), "capture directory must already exist");
            }
            let name = "W".repeat(256);
            assert!(validate_service_name(&name).is_ok());
            let mut layout_failures = Vec::new();
            // The two sidebar layouts have different widths/heights. Light only:
            // this is a layout/action diagnostic, not a new appearance matrix.
            for (device_fixture, width) in [
                (false, 520.0),
                (false, 1080.0),
                (true, 520.0),
                (true, 1080.0),
            ] {
                let size = Size::new(width, 480.0);
                let (mut state, initial_load) = boot();
                drop(initial_load);
                state.width = width;
                state.dark = false;
                state.accent = Theme::Light.palette().primary;
                let mut data = loaded();
                let mut remote = host(
                    "long-name-remote",
                    if device_fixture {
                        "Remote shell"
                    } else {
                        name.as_str()
                    },
                );
                if device_fixture {
                    remote.device_name = name.clone();
                    assert_eq!(remote.device_name.len(), 256);
                }
                data.hosts = vec![remote];
                data.services.clear();
                data.groups.clear();
                // Adding a host row requests a widget-only focus reveal.
                let load_navigation = update(&mut state, Message::Loaded(Ok(data)));
                assert_eq!(load_navigation.units(), 1);
                let original_hosts = state.hosts.clone();
                let original_owner = state.current_owner.clone();
                let terminal_request = state.terminal_request;
                let key = host_key(&state.hosts[0]);
                let select_id = Id::from(format!("centeralssh-control-3:{key:?}"));
                let open_id = Id::from(format!("centeralssh-control-5:{key:?}"));
                let detail_scroll = format!("ssh-host-details:{key:?}");
                let detail_id = Id::from(detail_scroll.clone());
                let actual_theme = theme(&state);
                let cache = settle_feedback(&mut state, size, Default::default(), &mut renderer);
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                assert!(focused(&mut ui, &renderer).is_empty());
                // apply rejects asynchronous work and all non-widget actions.
                apply(&mut ui, &renderer, load_navigation);
                assert!(
                    focused(&mut ui, &renderer).is_empty(),
                    "discovery must not choose initial focus"
                );
                tab_to(&mut ui, &renderer, &select_id);
                let list_names = names(&mut ui, &renderer, &name);
                assert_eq!(list_names.len(), 1, "Home mounts only the sidebar name");
                let list = &list_names[0];
                assert!(
                    list.scroll.id.is_none(),
                    "the sidebar is the anonymous scroll"
                );
                let navigation = inspect_navigation(&mut ui, &renderer);
                let row = navigation
                    .focused
                    .iter()
                    .find(|row| row.0 == select_id)
                    .unwrap()
                    .1;
                let row_visible = Rectangle {
                    x: row.x - list.scroll.offset.x,
                    y: row.y - list.scroll.offset.y,
                    ..row
                };
                let list_pixels = capture(
                    &mut ui,
                    &mut renderer,
                    &actual_theme,
                    captures.as_deref(),
                    if device_fixture {
                        "device-list"
                    } else {
                        "list"
                    },
                    size,
                );
                eprintln!(
                    "{width}: sidebar_name={list:?}, focused_row={row_visible:?}, device_fixture={device_fixture}"
                );
                // A tall wrapped sidebar row need not fit vertically. It must
                // remain horizontally contained and intersect its real viewport.
                let viewport = list.scroll.viewport;
                if row_visible.x < viewport.x - 1.0
                    || row_visible.x + row_visible.width > viewport.x + viewport.width + 1.0
                    || row_visible.y + row_visible.height <= viewport.y
                    || row_visible.y >= viewport.y + viewport.height
                {
                    layout_failures.push(format!(
                        "{width}: sidebar focus {row_visible:?} in {viewport:?}"
                    ));
                }
                let mut messages = enter(&mut ui, &mut renderer);
                assert!(matches!(messages.as_slice(), [Message::Select(target)] if target == &key));
                // Keep the keyboard selection for the sole reducer dispatch.
                // This separate right-edge click must hit the row, not its rail.
                if !device_fixture {
                    let overflowing = list.scroll.content.height > list.scroll.viewport.height;
                    if overflowing != (width == 520.0) {
                        layout_failures.push(format!(
                            "{width}: unexpected sidebar overflow {overflowing}"
                        ));
                    }
                    if overflowing {
                        // The four-pixel gap belongs to the sidebar, not the row.
                        // Compare its name-height band to the same columns below
                        // the name: a logical text width alone cannot detect ink
                        // painted outside the row into the scrollbar gutter.
                        let first_x = (row_visible.x + row_visible.width).ceil() as usize;
                        let end_x = first_x + 4;
                        let name_top = list.bounds.y - list.scroll.offset.y;
                        let first_y = name_top.floor() as usize;
                        let end_y = (name_top + list.bounds.height).ceil() as usize;
                        let reference_y =
                            (row_visible.y + row_visible.height / 2.0).floor() as usize;
                        let image_width = size.width as usize;
                        if end_x > image_width
                            || end_x as f32 > viewport.x + viewport.width
                            || end_y > size.height as usize
                            || reference_y >= size.height as usize
                            || (first_y..end_y).contains(&reference_y)
                        {
                            layout_failures.push(format!("{width}: invalid sidebar paint probe"));
                        } else {
                            let pixel = |x: usize, y: usize| {
                                let offset = (y * image_width + x) * 4;
                                &list_pixels[offset..offset + 4]
                            };
                            let mut outside_ink = 0;
                            for x in first_x..end_x {
                                for y in first_y..end_y {
                                    if pixel(x, y) != pixel(x, reference_y) {
                                        outside_ink += 1;
                                    }
                                }
                            }
                            if outside_ink != 0 {
                                layout_failures.push(format!(
                                    "{width}: sidebar name paints {outside_ink} pixels outside its row"
                                ));
                            }
                        }
                    }
                } else {
                    // The device preview shares a row with the chevron. Its
                    // paint must stop before that sibling, even without a rail.
                    let chevrons = names(&mut ui, &renderer, "›");
                    if let [chevron] = chevrons.as_slice() {
                        let chevron_visible = Rectangle {
                            x: chevron.bounds.x - chevron.scroll.offset.x,
                            y: chevron.bounds.y - chevron.scroll.offset.y,
                            ..chevron.bounds
                        };
                        let chevron_x = chevron_visible.x;
                        let column_right = chevron_x - 9.0; // production row spacing
                        let device_right = list.bounds.x - list.scroll.offset.x + list.bounds.width;
                        if !device_right.is_finite() || device_right > column_right + 1.0 {
                            layout_failures.push(format!(
                                "{width}: device preview logical right {device_right} exceeds column {column_right}"
                            ));
                        }
                        let first_x = (column_right + 1.0).ceil();
                        let end_x = (chevron_x - 1.0).floor();
                        let device_top = list.bounds.y - list.scroll.offset.y;
                        let first_y = device_top
                            .max(viewport.y)
                            .max(row_visible.y + 8.0)
                            .max(0.0)
                            .ceil();
                        let end_y = (device_top + list.bounds.height)
                            .min(viewport.y + viewport.height)
                            .min(row_visible.y + row_visible.height - 8.0)
                            .min(size.height)
                            .floor();
                        // A fixed pixel in left padding, safely past the focus
                        // border and before content, is the same-scanline surface.
                        let reference_x = (row_visible.x + 5.0).ceil();
                        let admitted = [
                            first_x,
                            end_x,
                            first_y,
                            end_y,
                            reference_x,
                            chevron_visible.x,
                            chevron_visible.y,
                            chevron_visible.width,
                            chevron_visible.height,
                        ]
                        .iter()
                        .all(|value| value.is_finite())
                            && chevron.scroll.id.is_none()
                            && chevron.scroll.offset == list.scroll.offset
                            && chevron.scroll.viewport == list.scroll.viewport
                            && chevron_visible.width > 0.0
                            && chevron_visible.height > 0.0
                            && chevron_visible.x >= row_visible.x - 1.0
                            && chevron_visible.y >= row_visible.y - 1.0
                            && chevron_visible.x + chevron_visible.width
                                <= row_visible.x + row_visible.width + 1.0
                            && chevron_visible.y + chevron_visible.height
                                <= row_visible.y + row_visible.height + 1.0
                            && first_x >= row_visible.x + 8.0
                            && end_x <= row_visible.x + row_visible.width - 8.0
                            && first_x < end_x
                            && first_y < end_y
                            && first_x >= 0.0
                            && end_x <= size.width
                            && first_x >= viewport.x
                            && end_x <= viewport.x + viewport.width
                            && first_y >= 0.0
                            && end_y <= size.height
                            && reference_x > row_visible.x + 4.0
                            && reference_x + 1.0 < row_visible.x + 9.0
                            && reference_x >= 0.0
                            && reference_x + 1.0 <= size.width
                            && reference_x >= viewport.x
                            && reference_x + 1.0 <= viewport.x + viewport.width;
                        if !admitted {
                            layout_failures.push(format!(
                                "{width}: invalid device preview paint probe: {list:?}, {chevron:?}, {row_visible:?}"
                            ));
                        } else {
                            let image_width = size.width as usize;
                            let pixel = |x: usize, y: usize| {
                                let offset = (y * image_width + x) * 4;
                                &list_pixels[offset..offset + 4]
                            };
                            let mut outside_ink = 0;
                            for y in first_y as usize..end_y as usize {
                                for x in first_x as usize..end_x as usize {
                                    if pixel(x, y) != pixel(reference_x as usize, y) {
                                        outside_ink += 1;
                                    }
                                }
                            }
                            eprintln!(
                                "{width}: device_preview_gap={first_x}..{end_x}, y={first_y}..{end_y}, reference_x={reference_x}, outside_ink={outside_ink}"
                            );
                            if outside_ink != 0 {
                                layout_failures.push(format!(
                                    "{width}: device preview paints {outside_ink} pixels into its sibling gap"
                                ));
                            }
                        }
                    } else {
                        layout_failures.push(format!(
                            "{width}: device preview needs one sidebar chevron, found {}",
                            chevrons.len()
                        ));
                    }
                }
                let right_edge = iced::Point::new(
                    row_visible.x + row_visible.width - 2.0,
                    row_visible.y + row_visible.height / 2.0,
                );
                let mut pointer_messages = Vec::new();
                let _ = ui.update(
                    &[
                        iced::Event::Mouse(mouse::Event::CursorMoved {
                            position: right_edge,
                        }),
                        iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(right_edge),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut pointer_messages,
                );
                if !matches!(pointer_messages.as_slice(), [Message::Select(target)] if target == &key)
                {
                    layout_failures.push(format!(
                        "{width}: sidebar right-edge click at {right_edge:?} emitted {pointer_messages:?}"
                    ));
                }
                // The pointer Select intent is inspected but never dispatched.
                let cache = ui.into_cache();
                // Select is the only application message dispatched by this test.
                assert_eq!(update(&mut state, messages.pop().unwrap()).units(), 0);
                assert_eq!(state.selected.as_ref(), Some(&key));
                let cache = settle_feedback(&mut state, size, cache, &mut renderer);
                let mut ui = Ui::build(view(&state), size, cache, &mut renderer);
                tab_to(&mut ui, &renderer, &open_id);
                let selected_names = names(&mut ui, &renderer, &name);
                assert_eq!(
                    selected_names.len(),
                    2,
                    "full view mounts sidebar and detail names"
                );
                assert_eq!(
                    selected_names
                        .iter()
                        .filter(|row| row.scroll.id.is_none())
                        .count(),
                    1
                );
                let detail = selected_names
                    .iter()
                    .find(|row| row.scroll.id.as_ref() == Some(&detail_id))
                    .expect("the detail name belongs to its named scroll");
                let navigation = inspect_navigation(&mut ui, &renderer);
                let open = navigation
                    .focused
                    .iter()
                    .find(|row| row.0 == open_id)
                    .unwrap()
                    .1;
                let _ = capture(
                    &mut ui,
                    &mut renderer,
                    &actual_theme,
                    captures.as_deref(),
                    if device_fixture {
                        "device-detail"
                    } else {
                        "detail"
                    },
                    size,
                );
                eprintln!(
                    "{width}: detail_name={detail:?}, focused_open={open:?}, device_fixture={device_fixture}"
                );
                let viewport = detail.scroll.viewport;
                let bounds = detail.bounds;
                // A full 256-W name must wrap in details: size29 for a shell,
                // size13 for a device. The existing shell threshold stays intact.
                if (!device_fixture && bounds.height < 58.0)
                    || (device_fixture && bounds.height < 26.0)
                    || bounds.x < viewport.x - 1.0
                    || bounds.x + bounds.width > viewport.x + viewport.width + 1.0
                    || viewport.height <= 0.0
                    || viewport.x < 0.0
                    || viewport.y < 0.0
                    || viewport.x + viewport.width > size.width + 1.0
                    || viewport.y + viewport.height > size.height + 1.0
                {
                    layout_failures.push(format!("{width}: complete detail name {detail:?}"));
                }
                // Open is outside the details scroll, so compare against the
                // window, not the name viewport; never dispatch its Connect.
                if open.x < 0.0
                    || open.y < 0.0
                    || open.x + open.width > size.width + 1.0
                    || open.y + open.height > size.height + 1.0
                    || open.y < viewport.y + viewport.height - 1.0
                {
                    layout_failures.push(format!(
                        "{width}: Open footer {open:?}, detail {viewport:?}"
                    ));
                }
                let messages = enter(&mut ui, &mut renderer);
                assert!(
                    matches!(messages.as_slice(), [Message::Connect(target, owner)]
                    if target == &key && Some(owner) == original_owner.as_ref())
                );
                drop(messages);
                // Reach the end of the complete name through the existing page
                // operation. A clipped one-line layout still fails above.
                if viewport.height > 0.0 {
                    let steps =
                        (detail.scroll.content.height / viewport.height).ceil() as usize + 1;
                    assert!(steps <= 128, "the fixed fixture must have bounded paging");
                    let mut end_visible = false;
                    for _ in 0..=steps {
                        let navigation = inspect_navigation(&mut ui, &renderer);
                        let scroll = navigation
                            .scrolls
                            .iter()
                            .find(|row| row.0.as_ref() == Some(&detail_id))
                            .unwrap();
                        let bottom = bounds.y + bounds.height - scroll.3.y;
                        if bottom >= scroll.1.y - 1.0
                            && bottom <= scroll.1.y + scroll.1.height + 1.0
                        {
                            end_visible = true;
                            break;
                        }
                        apply(
                            &mut ui,
                            &renderer,
                            keyboard::scroll_page(detail_scroll.clone(), true),
                        );
                    }
                    if !end_visible {
                        layout_failures.push(format!(
                            "{width}: detail name end cannot be paged into view"
                        ));
                    }
                }
                assert_eq!(focused(&mut ui, &renderer), [open_id]);
                drop(ui);
                assert_eq!(state.hosts, original_hosts);
                assert_eq!(state.current_owner, original_owner);
                assert!(state.services.is_empty() && state.groups.is_empty());
                assert_eq!(state.terminal_request, terminal_request);
                assert!(state.pending_terminal.is_none() && !state.busy && !state.creating);
                assert_eq!(state.selected.as_ref(), Some(&key));
            }
            // Keep both scenes at both widths for both fixtures before layout failures.
            assert!(
                layout_failures.is_empty(),
                "remote name/controls must remain readable: {layout_failures:?}"
            );
        }

        #[test]
        fn local_shell_page_keys_reach_access_tail_beyond_all_tab_stops() {
            let (mut state, _) = boot();
            state.width = 520.0;
            let mut data = loaded();
            data.hosts.push(host("remote", "Remote shell"));
            data.groups = (0..24)
                .map(|index| GroupRecord {
                    id: format!("group-{index}"),
                    name: format!("Review group {index}: shared with the engineering team"),
                    members: vec![],
                    resources: vec![],
                    created_at: 0,
                })
                .collect();
            data.services.push(ServiceConfig {
                terminal_protocol: None,
                id: "local".into(),
                name: "My shell".into(),
                host: "127.0.0.1".into(),
                port: 1234,
                group_ids: data.groups.iter().map(|group| group.id.clone()).collect(),
                enabled: true,
                owner: data.owner.clone(),
            });
            drop(update(&mut state, Message::Loaded(Ok(data))));
            let services = state.services.clone();
            let owner = state.current_owner.clone();
            let page = |down| {
                key_event(
                    keyboard::tests::page_key(down, keys::Modifiers::empty()),
                    iced::event::Status::Ignored,
                    iced::window::Id::unique(),
                )
                .unwrap()
            };
            let down = update(&mut state, page(true));
            let up = update(&mut state, page(false));
            let mut renderer = renderer();
            let mut ui = Ui::build(
                view(&state),
                Size::new(520.0, 480.0),
                Default::default(),
                &mut renderer,
            );
            let scroll = |probe: &NavigationProbe| {
                let row = probe
                    .scrolls
                    .iter()
                    .find(|row| row.0.as_ref() == Some(&Id::new("ssh-local-details")))
                    .unwrap();
                (row.1, row.2, row.3)
            };
            let count = inspect_navigation(&mut ui, &renderer).controls.len();
            let mut farthest_tab = 0.0_f32;
            for _ in 0..count * 2 {
                apply(&mut ui, &renderer, keyboard::focus_cycle(None, false));
                let (viewport, content, translation) =
                    scroll(&inspect_navigation(&mut ui, &renderer));
                assert!(viewport.height > 0.0 && content.height > viewport.height);
                farthest_tab = farthest_tab.max(translation.y + viewport.height);
            }
            let (viewport, content, _) = scroll(&inspect_navigation(&mut ui, &renderer));
            assert!(
                farthest_tab < content.height - 1.0,
                "the configured-access tail must extend beyond every keyboard focus stop",
            );
            assert!(viewport.y >= 0.0 && viewport.y + viewport.height <= 480.5);
            apply(
                &mut ui,
                &renderer,
                keyboard::focus("centeralssh-control-4:local"),
            );
            let before = scroll(&inspect_navigation(&mut ui, &renderer)).2.y;
            let mut messages = Vec::new();
            let _ = ui.update(
                &[keyboard::tests::page_key(true, keys::Modifiers::empty())],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "paging must not remove the focused shell"
            );
            apply(&mut ui, &renderer, down);
            assert!(scroll(&inspect_navigation(&mut ui, &renderer)).2.y > before);
            let steps = ((content.height - viewport.height) / viewport.height).ceil() as usize + 1;
            assert!(steps <= 128);
            for _ in 0..steps {
                apply(
                    &mut ui,
                    &renderer,
                    keyboard::scroll_page("ssh-local-details", true),
                );
            }
            let bottom = scroll(&inspect_navigation(&mut ui, &renderer));
            assert_eq!(bottom.2.y, (bottom.1.height - bottom.0.height).round());
            apply(&mut ui, &renderer, up);
            assert!(scroll(&inspect_navigation(&mut ui, &renderer)).2.y < bottom.2.y);
            for _ in 0..steps {
                apply(
                    &mut ui,
                    &renderer,
                    keyboard::scroll_page("ssh-local-details", false),
                );
            }
            assert_eq!(scroll(&inspect_navigation(&mut ui, &renderer)).2.y, 0.0);
            assert_eq!(
                focused(&mut ui, &renderer),
                [Id::new("centeralssh-control-4:local")],
            );
            drop(ui);
            assert_eq!(state.services, services);
            assert_eq!(state.current_owner, owner);
            assert!(state.selected.is_none() && !state.creating && !state.busy);
        }

        #[test]
        fn expose_page_keys_reach_error_and_account_tails_without_changing_the_draft() {
            fn fixture(id: &str, label: &str) -> State {
                let (mut state, _) = boot();
                drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                state.width = 520.0;
                drop(update(&mut state, Message::Add));
                state.draft_service_id = id.into();
                state.name = "Retained draft".into();
                state.name_error = Some(format!(
                    "{label}: {}",
                    "long validation details ".repeat(80)
                ));
                state.draft_owner.as_mut().unwrap().account_id = "public-account-".repeat(128);
                state.selected_groups.insert("retained-group".into());
                state
            }
            fn page(down: bool) -> Message {
                key_event(
                    keyboard::tests::page_key(down, keys::Modifiers::empty()),
                    iced::event::Status::Ignored,
                    iced::window::Id::unique(),
                )
                .unwrap()
            }
            let mut state = fixture("paging-draft", "Original");
            let replacement = fixture("paging-draft", "Updated");
            let other = fixture("new-draft", "New");
            let owner = state.draft_owner.clone();
            let groups = state.selected_groups.clone();
            let down = update(&mut state, page(true));
            let up = update(&mut state, page(false));
            keyboard::tests::probe_confirmation_pages(
                [view(&state), view(&replacement)],
                Some(view(&other)),
                down,
                up,
                "ssh-create-fields:paging-draft",
                "centeralssh-control-6:",
                Size::new(520.0, 480.0),
            );
            assert!(state.creating && !state.busy);
            assert_eq!(state.name, "Retained draft");
            assert_eq!(state.draft_service_id, "paging-draft");
            assert_eq!(state.draft_owner, owner);
            assert_eq!(state.selected_groups, groups);
        }
    }

    #[test]
    fn host_page_keys_reach_details_without_changing_selection_or_focus() {
        const SCROLL: &str = r#"ssh-host-details:("account", "device", "selected")"#;
        const OPEN: &str = r#"centeralssh-control-5:("account", "device", "selected")"#;
        fn page(down: bool) -> Message {
            key_event(
                keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            )
            .expect("unmodified ignored page key")
        }
        fn fixture(id: &str, label: &str) -> State {
            let (mut state, _) = boot();
            let mut data = loaded();
            let mut remote = host(id, "Remote shell");
            remote.device_name = format!("{label}: {}", "public device details ".repeat(64));
            data.hosts.push(remote);
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let _ = update(&mut state, Message::Resized(520.0));
            let key = host_key(&state.hosts[0]);
            let _ = update(&mut state, Message::Select(key));
            state.name = "retained shell draft".into();
            state.terminal_request = 41;
            state
        }

        let mut state = fixture("selected", "Original");
        let replacement = fixture("selected", "Refreshed");
        let other_host = fixture("other", "Different host");
        let selected = state.selected.clone();
        let down = update(&mut state, page(true));
        let up = update(&mut state, page(false));
        keyboard::tests::probe_confirmation_pages(
            [view(&state), view(&replacement)],
            Some(view(&other_host)),
            down,
            up,
            SCROLL,
            OPEN,
            Size::new(520.0, 480.0),
        );
        assert_eq!(state.selected, selected);
        assert_eq!(state.terminal_request, 41);
        assert_eq!(state.name, "retained shell draft");
        assert!(!state.busy && !state.creating && state.account_confirmation.is_none());

        let _ = update(&mut state, Message::Add);
        assert!(state.creating && state.selected.is_some());
        assert!(update(&mut state, page(true)).units() > 0);
        let _ = update(&mut state, Message::Home);
        assert!(state.selected.is_none() && !state.creating);
        // Home returns to the local overview, which supports paging too.
        assert_eq!(update(&mut state, page(false)).units(), 1);
        state.selected = selected.clone();
        state.hosts.clear();
        // An unavailable selected host renders the same local overview fallback.
        assert_eq!(update(&mut state, page(true)).units(), 1);
        assert_eq!(state.selected, selected);
    }

    #[test]
    fn offline_refresh_preserves_action_focus_without_enabling_busy_actions() {
        use iced::advanced::widget::operation::{Focusable, Operation};
        use iced::advanced::widget::{Id, Tree};
        use iced::advanced::{Layout, Shell, layout, mouse};
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct Probe {
            assign: Option<Id>,
            focused: Vec<Id>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: iced::Rectangle,
                state: &mut dyn Focusable,
            ) {
                if let Some(target) = &self.assign {
                    if id == Some(target) {
                        state.focus();
                    } else {
                        state.unfocus();
                    }
                }
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.focused.push(id.clone());
                }
            }
        }
        fn sample(
            state: &State,
            tree: &mut Tree,
            renderer: &iced::Renderer,
            assign: Option<&Id>,
            press: Option<key::Named>,
        ) -> (Vec<Id>, Vec<Message>) {
            let mut element = view(state);
            element.as_widget().diff(tree);
            let viewport = iced::Rectangle::with_size(Size::new(520.0, 480.0));
            let node = element.as_widget_mut().layout(
                tree,
                renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut probe = Probe {
                assign: assign.cloned(),
                ..Probe::default()
            };
            element
                .as_widget_mut()
                .operate(tree, Layout::new(&node), renderer, &mut probe);
            let mut messages = Vec::new();
            if let Some(named) = press {
                let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: keys::Key::Named(named),
                    modified_key: keys::Key::Named(named),
                    physical_key: key::Physical::Code(if named == key::Named::Enter {
                        key::Code::Enter
                    } else {
                        key::Code::Space
                    }),
                    location: keys::Location::Standard,
                    modifiers: keys::Modifiers::empty(),
                    text: None,
                    repeat: false,
                });
                element.as_widget_mut().update(
                    tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            (probe.focused, messages)
        }

        let renderer = futures::executor::block_on(
            <iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ),
        )
        .expect("the existing CPU renderer supports headless widget tests");
        for (remote_action, owner_known) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let (mut state, _) = boot();
            let mut data = loaded();
            data.hosts.push(host("remote", "Remote shell"));
            data.services.push(ServiceConfig {
                terminal_protocol: None,
                id: "local".into(),
                name: "Local shell".into(),
                host: "127.0.0.1".into(),
                port: 1234,
                group_ids: vec![],
                enabled: true,
                owner: data.owner.clone(),
            });
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let _ = update(&mut state, Message::Resized(520.0));
            let remote_key = host_key(&state.hosts[0]);
            if remote_action {
                let _ = update(&mut state, Message::Select(remote_key.clone()));
            }
            let target = Id::from(if remote_action {
                format!("centeralssh-control-5:{remote_key:?}")
            } else {
                "centeralssh-control-4:local".into()
            });
            let selected = state.selected.clone();
            let mut tree = Tree::new(view(&state).as_widget());
            assert_eq!(
                sample(&state, &mut tree, &renderer, Some(&target), None).0,
                std::slice::from_ref(&target),
            );

            // A discovery failure may retain the verified owner as well as the rows.
            // Neither retained identity nor keyboard focus makes a cached host current.
            let unavailable = || {
                LoadFailure::from(if owner_known {
                    "Could not discover shells: fixture read failed"
                } else {
                    "provider offline"
                })
                .with_owner(owner_known.then(|| data.owner.clone().unwrap()))
            };
            let _ = update(&mut state, Message::Loaded(Err(unavailable())));
            assert_eq!(state.current_owner.is_some(), owner_known);
            assert_eq!(state.hosts, data.hosts);
            assert!(!state.online && !state.busy);
            assert_eq!(
                sample(&state, &mut tree, &renderer, None, None).0,
                std::slice::from_ref(&target),
            );
            for recovers in [false, true] {
                let _ = update(&mut state, Message::Refresh);
                assert!(state.busy && state.refreshing && !state.online);
                for named in [key::Named::Enter, key::Named::Space] {
                    let (focused, messages) =
                        sample(&state, &mut tree, &renderer, None, Some(named));
                    assert_eq!(focused, std::slice::from_ref(&target));
                    assert!(messages.is_empty(), "refresh cannot activate an action");
                }
                let result = if recovers {
                    Ok(data.clone())
                } else {
                    Err(unavailable())
                };
                let _ = update(&mut state, Message::Loaded(result));
                for named in [key::Named::Enter, key::Named::Space] {
                    let (focused, messages) =
                        sample(&state, &mut tree, &renderer, None, Some(named));
                    assert_eq!(focused, std::slice::from_ref(&target));
                    match messages.as_slice() {
                        [] if remote_action && !recovers => {}
                        [Message::Connect(key, owner)] if remote_action && recovers => {
                            assert_eq!(key, &remote_key);
                            assert_eq!(Some(owner), state.current_owner.as_ref());
                        }
                        [Message::Remove(id)] if !remote_action => assert_eq!(id, "local"),
                        _ => panic!("the same remote action must wait for successful discovery"),
                    }
                }
                assert_eq!(state.selected, selected);
                assert!(!state.busy && !state.refreshing);
                assert_eq!(state.online, recovers);
                assert_eq!(state.terminal_request, 0);
                if remote_action && !recovers {
                    let error = state.refresh_error.clone();
                    let task = update_with_connect(
                        &mut state,
                        Message::Connect(remote_key.clone(), data.owner.clone().unwrap()),
                        |_, _| panic!("failed discovery cannot launch a cached remote shell"),
                    );
                    assert_eq!(task.units(), 0);
                    assert!(!state.busy && state.pending_terminal.is_none());
                    assert_eq!(state.refresh_error, error);
                    assert_eq!(state.terminal_request, 0);
                }
            }

            // Both owned operations stay disabled. A terminal launch retains only
            // its initiating control's focus; removing a shell clears it.
            let action = if remote_action {
                Message::Connect(remote_key, loaded().owner.unwrap())
            } else {
                Message::Remove("local".into())
            };
            let _ = update_with_connect(&mut state, action, |_, _| Task::none());
            assert!(state.busy && !state.refreshing);
            for named in [key::Named::Enter, key::Named::Space] {
                let (focused, messages) = sample(&state, &mut tree, &renderer, None, Some(named));
                if remote_action {
                    assert_eq!(focused, std::slice::from_ref(&target));
                } else {
                    assert!(focused.is_empty());
                }
                assert!(
                    messages.is_empty(),
                    "owned work cannot activate another action"
                );
            }
        }
    }

    #[test]
    fn shutdown_page_keys_scroll_diagnostics_without_changing_cleanup_state() {
        fn page(down: bool) -> Message {
            key_event(
                keyboard::tests::page_key(down, iced::keyboard::Modifiers::empty()),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            )
            .expect("unmodified ignored page key")
        }

        fn fixture(failed: bool, label: &str) -> State {
            let (mut state, _) = boot();
            state.close_requested = Some(iced::window::Id::unique());
            state.shutdown_started = true;
            state.busy = true;
            state.name = "retained shell draft".into();
            state.terminal_request = 41;
            let diagnostic = format!(
                "{label}: {}",
                "unbroken-cleanup-diagnostic-path".repeat(128)
            );
            let result = if failed {
                Err(diagnostic)
            } else {
                Ok(ShutdownCompletion::LocalClosed {
                    registration_error: diagnostic,
                })
            };
            assert_eq!(
                update_with_effects(
                    &mut state,
                    Message::ShutdownFinished(result),
                    |_, _| panic!("cleanup completion cannot open a terminal"),
                    || panic!("cleanup completion cannot retry itself"),
                )
                .units(),
                0,
            );
            state
        }

        for failed in [false, true] {
            let mut state = fixture(failed, "Original diagnostic");
            let replacement = fixture(failed, "Replacement diagnostic");
            let other_screen = fixture(!failed, "Different cleanup state");
            let original_failure = state.shutdown_failed.clone();
            let original_pending = state.shutdown_pending.clone();
            let original_close = state.close_requested;
            let down = update_with_effects(
                &mut state,
                page(true),
                |_, _| panic!("paging cannot open a terminal"),
                || panic!("paging cannot retry cleanup"),
            );
            let up = update_with_effects(
                &mut state,
                page(false),
                |_, _| panic!("paging cannot open a terminal"),
                || panic!("paging cannot retry cleanup"),
            );
            let (scroll_id, focused) = if failed {
                (
                    "ssh-failed-cleanup-details",
                    "exit-unconfirmed-shell-cleanup",
                )
            } else {
                ("ssh-pending-cleanup-details", "retry-shell-cleanup")
            };
            keyboard::tests::probe_confirmation_pages(
                [view(&state), view(&replacement)],
                Some(view(&other_screen)),
                down,
                up,
                scroll_id,
                focused,
                iced::Size::new(520.0, 480.0),
            );
            assert_eq!(state.shutdown_failed, original_failure);
            assert_eq!(state.shutdown_pending, original_pending);
            assert_eq!(state.close_requested, original_close);
            assert!(state.busy && !state.shutdown_started);
            assert_eq!(state.terminal_request, 41);
            assert_eq!(state.name, "retained shell draft");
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
            let mut data = loaded();
            let id = format!("{prefix}-public-service-").repeat(128);
            data.services.push(ServiceConfig {
                terminal_protocol: None,
                id: id.clone(),
                name: format!("{prefix} saved shell"),
                host: "127.0.0.1".into(),
                port: 1234,
                group_ids: vec![],
                enabled: true,
                owner: None,
            });
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let _ = update(&mut state, Message::Resized(520.0));
            let _ = update(&mut state, Message::ReviewAccount(id));
            state.name = "retained shell draft".into();
            state
        }
        let mut state = fixture("original");
        let replacement = fixture("replacement");
        let target = state.account_confirmation.as_ref().unwrap().service.clone();
        let down = update(&mut state, page(true));
        let up = update(&mut state, page(false));
        keyboard::tests::probe_confirmation_pages(
            [view(&state), view(&replacement)],
            None,
            down,
            up,
            "ssh-account-details",
            "cancel-shell-account",
            iced::Size::new(520.0, 480.0),
        );
        assert_eq!(state.account_confirmation.as_ref().unwrap().service, target);
        assert!(state.account_confirmation.as_ref().unwrap().matches(&state));
        assert!(!state.busy);
        assert_eq!(state.name, "retained shell draft");
        let _ = update(&mut state, Message::Cancel);
        assert!(state.account_confirmation.is_none());
        assert!(state.selected.is_none() && !state.creating);
        // Cancel returns to the pageable local overview without reopening a review.
        assert_eq!(update(&mut state, page(true)).units(), 1);
        state.creating = true;
        assert!(update(&mut state, page(false)).units() > 0);
        assert_eq!(state.name, "retained shell draft");
    }

    #[test]
    fn ready_status_corrects_default_accent_on_actual_header_surface() {
        let (mut state, _) = boot();
        state.initial_loading = false;
        state.online = true;
        state.dark = false;
        state.accent = Color::from_rgb8(0x58, 0x65, 0xf2);
        let theme = theme(&state);
        let surface = ui_tones(&theme).surface;
        assert_eq!(surface, Color::from_rgb8(0xf8, 0xf9, 0xfb));
        assert!(quantized_text_contrast(state.accent, surface) < 4.5);
        let foreground = connection_status_style(&state, &theme).color.unwrap();
        assert_eq!(foreground.a, 1.0);
        assert!(quantized_text_contrast(foreground, surface) >= 4.6);
        assert_eq!(theme.palette().primary, state.accent);
    }

    #[test]
    fn ready_status_preserves_readable_accents_and_handles_custom_alpha() {
        let (mut state, _) = boot();
        state.initial_loading = false;
        state.online = true;
        for dark in [false, true] {
            state.dark = dark;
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
                for alpha in [0.0, 0.5, 1.0] {
                    state.accent = accent.scale_alpha(alpha);
                    let theme = theme(&state);
                    let surface = ui_tones(&theme).surface;
                    let foreground = connection_status_style(&state, &theme).color.unwrap();
                    assert_eq!(foreground.a, 1.0);
                    assert!(quantized_text_contrast(foreground, surface) >= 4.6);
                    if alpha == 1.0 && quantized_text_contrast(accent, surface) >= 4.6 {
                        assert_eq!(foreground, accent);
                    }
                    // "Always" is normal explanatory text on the raised form,
                    // not a disabled control. Exercise the production style on
                    // that distinct surface, including black/white OS accents.
                    let access_surface = ui_tones(&theme).raised;
                    let access_foreground = always_access_style(&theme).color.unwrap();
                    assert_eq!(access_foreground.a, 1.0);
                    assert!(quantized_text_contrast(access_foreground, access_surface) >= 4.6);
                    if alpha == 1.0 && quantized_text_contrast(accent, access_surface) >= 4.6 {
                        assert_eq!(access_foreground, accent);
                    }
                    assert_eq!(state.accent, accent.scale_alpha(alpha));
                    assert_eq!(theme.palette().primary, state.accent);
                }
            }
        }
    }

    #[test]
    fn ready_status_adjustment_preserves_loading_and_offline_styles() {
        let (mut state, _) = boot();
        for dark in [false, true] {
            state.dark = dark;
            state.initial_loading = true;
            state.online = true;
            let theme = theme(&state);
            assert_eq!(
                connection_status_style(&state, &theme).color,
                Some(muted(&state))
            );
            state.initial_loading = false;
            state.online = false;
            assert_eq!(
                connection_status_style(&state, &theme),
                danger_text_style(&theme)
            );
        }
    }

    #[test]
    fn focused_name_outline_corrects_dark_black_os_accent() {
        let (mut state, _) = boot();
        state.dark = true;
        state.accent = Color::BLACK;
        let theme = theme(&state);
        let status = text_input::Status::Focused { is_hovered: false };
        let original = text_input::default(&theme, status);
        let iced::Background::Color(background) = original.background else {
            panic!("the actual name field has a solid background");
        };
        assert!(quantized_text_contrast(original.border.color, background) < 3.0);
        assert!(quantized_text_contrast(original.border.color, ui_tones(&theme).raised) < 3.0);
        let corrected = focused_input_style(&theme, status);
        assert_eq!(corrected.border.width, 2.0);
        for surface in [background, ui_tones(&theme).raised] {
            assert!(quantized_text_contrast(corrected.border.color, surface) >= 3.0);
        }
    }

    #[test]
    fn focused_name_outline_preserves_readable_accents_and_other_styles() {
        let (mut state, _) = boot();
        for dark in [false, true] {
            state.dark = dark;
            for accent in [
                Color::BLACK,
                Color::WHITE,
                Theme::Dark.palette().primary,
                Theme::Light.palette().primary,
                Color::from_rgb8(0x00, 0x78, 0xd7),
                Color::from_rgb8(0xff, 0xe6, 0x00),
                Color::from_rgb8(0x14, 0x1e, 0x2d),
                Color::from_rgb8(0x8f, 0x6b, 0x80),
                Color::from_rgb8(0xff, 0x00, 0xff),
                Color::from_rgb8(0x00, 0xff, 0xff),
            ] {
                state.accent = accent;
                let theme = theme(&state);
                for is_hovered in [false, true] {
                    let status = text_input::Status::Focused { is_hovered };
                    let original = text_input::default(&theme, status);
                    let corrected = focused_input_style(&theme, status);
                    let iced::Background::Color(background) = original.background else {
                        panic!("the actual name field has a solid background");
                    };
                    let surfaces = [background, ui_tones(&theme).raised];
                    assert_eq!(original.border.color.a, 1.0);
                    assert_eq!(background.a, 1.0);
                    assert_eq!(original.placeholder.a, 1.0);
                    assert!(quantized_text_contrast(corrected.placeholder, background) >= 4.5);
                    if quantized_text_contrast(original.placeholder, background) >= 4.5 {
                        assert_eq!(corrected.placeholder, original.placeholder);
                    }
                    for surface in surfaces {
                        assert!(
                            quantized_text_contrast(corrected.border.color, surface) >= 3.0,
                            "focus must remain visible: dark={dark}, accent={accent:?}"
                        );
                    }
                    let unchanged = surfaces.into_iter().all(|surface| {
                        quantized_text_contrast(original.border.color, surface) >= 3.0
                    });
                    assert_eq!(corrected.border.width, 2.0);
                    if unchanged {
                        assert_eq!(
                            corrected.border,
                            Border {
                                width: 2.0,
                                ..original.border
                            }
                        );
                    } else {
                        assert_eq!(corrected.border.color, ui_tones(&theme).text);
                        assert_ne!(
                            corrected.border.width,
                            text_input::default(&theme, text_input::Status::Hovered)
                                .border
                                .width
                        );
                    }
                    assert_eq!(
                        corrected,
                        text_input::Style {
                            placeholder: corrected.placeholder,
                            border: Border {
                                color: corrected.border.color,
                                width: corrected.border.width,
                                ..original.border
                            },
                            ..original
                        }
                    );
                }
                for status in [
                    text_input::Status::Active,
                    text_input::Status::Hovered,
                    text_input::Status::Disabled,
                ] {
                    let original = text_input::default(&theme, status);
                    let corrected = focused_input_style(&theme, status);
                    if status == text_input::Status::Disabled {
                        assert_eq!(corrected, original);
                    } else {
                        let iced::Background::Color(background) = original.background else {
                            panic!("the enabled name field has a solid background");
                        };
                        assert_eq!(background.a, 1.0);
                        assert_eq!(original.placeholder.a, 1.0);
                        assert!(quantized_text_contrast(corrected.placeholder, background) >= 4.5);
                        if quantized_text_contrast(original.placeholder, background) >= 4.5 {
                            assert_eq!(corrected.placeholder, original.placeholder);
                        }
                        assert_eq!(
                            corrected,
                            text_input::Style {
                                placeholder: corrected.placeholder,
                                ..original
                            }
                        );
                    }
                }
                assert_eq!(theme.palette().primary, accent);
                assert_eq!(state.accent, accent);
            }
        }
    }

    #[test]
    fn enabled_name_placeholder_corrects_light_contrast_and_preserves_readable_colors() {
        let (mut state, _) = boot();
        state.dark = false;
        let light = theme(&state);
        let original = text_input::default(&light, text_input::Status::Active);
        let iced::Background::Color(background) = original.background else {
            panic!("the actual name field has a solid background");
        };
        // Source07 rendered 47 solid glyph pixels at RGB 127,142,164 (2.916:1).
        // Check actual stock-style contrast without inferring its color from those glyphs.
        assert_eq!(background.into_rgba8(), [238, 240, 243, 255]);
        assert!(quantized_text_contrast(original.placeholder, background) < 3.0);
        let corrected = focused_input_style(&light, text_input::Status::Active);
        assert!(quantized_text_contrast(corrected.placeholder, background) >= 4.6);
        assert_ne!(corrected.placeholder, original.placeholder);
        assert_eq!(
            corrected,
            text_input::Style {
                placeholder: corrected.placeholder,
                ..original
            }
        );

        for dark in [false, true] {
            state.dark = dark;
            let current_theme = theme(&state);
            let background = current_theme.extended_palette().background.base.color;
            let muted_readable = if dark {
                Color::from_rgb8(180, 190, 205)
            } else {
                Color::from_rgb8(60, 70, 85)
            };
            for requested in [current_theme.palette().text, muted_readable] {
                assert_eq!(requested.a, 1.0);
                assert!(quantized_text_contrast(requested, background) >= 4.5);
                assert_eq!(
                    readable_input_placeholder(&current_theme, background, requested),
                    requested,
                    "already-readable placeholder colors must remain exact",
                );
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

    #[tokio::test]
    async fn publication_failure_keeps_discovery_available_and_retry_feedback_current() {
        use centeral_sdk::host_control::{CONTROL_VERSION, ControlCapability, HostEndpoint};
        use centeral_sdk::protocol::{
            AppRecord, ConnectionPolicy, DeviceRecord, PreparedTunnelPublication, Request,
            ResourceKey, ResourceKind, ResourceRecord, Response, TunnelEndpointProtocol,
            TunnelRecord,
        };
        use centeral_sdk::publication_lease::{
            PublicationLeaseMessage, write_publication_lease_message,
        };
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncReadExt;

        type LeaseWorkers = tokio::sync::Mutex<tokio::task::JoinSet<std::io::Result<()>>>;
        async fn stop_fixture_lease(
            stop: &tokio::sync::watch::Sender<bool>,
            workers: &LeaseWorkers,
        ) -> Result<(), String> {
            let _ = stop.send_replace(true);
            // join_next is cancellation-safe: an interrupted retirement leaves
            // the worker owned here for the unconditional final cleanup below.
            let mut workers = workers.lock().await;
            let joined = tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(result) = workers.join_next().await {
                    result
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                }
                Ok::<(), String>(())
            })
            .await;
            match joined {
                Ok(result) => result,
                Err(error) => {
                    workers.abort_all();
                    let drained = tokio::time::timeout(Duration::from_secs(3), async {
                        while workers.join_next().await.is_some() {}
                    })
                    .await;
                    Err(format!(
                        "fixture lease join timed out: {error}; abort drain: {drained:?}"
                    ))
                }
            }
        }

        #[derive(Clone, Default)]
        struct FixtureState {
            reject_publication: bool,
            reject_tunnel_listing: bool,
            fail_read: Option<&'static str>,
            fail_read_before_registration: bool,
            after_registration: bool,
            calls: Vec<&'static str>,
            tunnel: Option<TunnelRecord>,
            reserved: Option<TunnelRecord>,
            lease_attached: bool,
            records: Vec<HostRecord>,
            retirements: Vec<String>,
        }

        impl FixtureState {
            fn next_load(&mut self, reject_publication: bool, fail_read: Option<&'static str>) {
                self.reject_publication = reject_publication;
                self.reject_tunnel_listing = false;
                self.fail_read = fail_read;
                self.fail_read_before_registration = false;
                self.after_registration = false;
                self.calls.clear();
            }

            fn next_probe(&mut self, reject_tunnel_listing: bool, fail_read: Option<&'static str>) {
                self.next_load(false, fail_read);
                self.reject_tunnel_listing = reject_tunnel_listing;
                self.fail_read_before_registration = true;
            }
        }

        fn unexpected_host_start() -> std::future::Ready<Result<HostEndpoint, String>> {
            panic!("a failed or read-only presence check must not start a replacement host");
        }

        fn snapshot(fixture: &Mutex<FixtureState>) -> FixtureState {
            fixture
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }

        struct PublicationProvider {
            state: Arc<Mutex<FixtureState>>,
            service: ServiceConfig,
            endpoint: HostEndpoint,
            remote: HostRecord,
            lease: HostEndpoint,
            generation: String,
            lease_stop: tokio::sync::watch::Sender<bool>,
            lease_workers: Arc<LeaseWorkers>,
        }

        impl centeral_sdk::Handler for PublicationProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                let rejected = |code: &str, message: &str| Response::Error {
                    code: code.into(),
                    message: message.into(),
                };
                if app_id != centeralssh_core::APP_ID {
                    self.state.lock().unwrap().calls.push("unexpected");
                    return rejected("fixture_identity", "unexpected application identity");
                }
                let resource_id = format!("hosts/device-a/{}", self.service.id);
                let request = match request {
                    Request::RetireTunnelPublication {
                        tunnel_id,
                        control_capability,
                        generation,
                        retirement,
                    } => {
                        let valid_record = retirement.as_ref().is_some_and(|retirement| {
                            retirement.resource_id == resource_id
                                && retirement.key == "service"
                                && serde_json::from_slice::<HostRecord>(&retirement.value)
                                    .is_ok_and(|record| {
                                        !record.active
                                            && record.service_id == self.service.id
                                            && record.account_id == "account-a"
                                            && record.device_id == "device-a"
                                    })
                        });
                        if tunnel_id != self.service.id
                            || control_capability != self.endpoint.capability
                            || generation != self.generation
                            || !valid_record
                        {
                            self.state.lock().unwrap().calls.push("unexpected");
                            return rejected("fixture_retirement", "wrong owned lease retirement");
                        }
                        // Confirm retirement only after the actual lifetime task is joined.
                        if let Err(error) =
                            stop_fixture_lease(&self.lease_stop, &self.lease_workers).await
                        {
                            return rejected("fixture_lease_join", &error);
                        }
                        Request::RemoveControlledTunnel {
                            tunnel_id,
                            control_capability,
                            retirement,
                        }
                    }
                    request => request,
                };
                let preparing = matches!(&request, Request::PrepareControlledTunnelPublication(_));
                let mut state = self.state.lock().unwrap();
                match request {
                    Request::Ping => Response::Pong,
                    Request::RegisterApp(app) => Response::App(AppRecord {
                        id: app_id.into(),
                        display_name: app.display_name,
                        protocols: app.protocols,
                    }),
                    Request::GetIdentity => Response::Identity {
                        public_key: "account-a".into(),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    Request::ListDevices => Response::Devices(vec![DeviceRecord {
                        id: "device-a".into(),
                        name: "Local device".into(),
                        platform: "fixture".into(),
                        added_at: 0,
                        last_seen_at: 0,
                        current: true,
                        revoked: false,
                    }]),
                    Request::GetStreamControlVersion => Response::StreamControlVersion {
                        version: CONTROL_VERSION,
                    },
                    Request::ListGroups => {
                        state.calls.push("groups");
                        if (state.after_registration || state.fail_read_before_registration)
                            && state.fail_read == Some("groups")
                        {
                            return rejected("fixture_groups_failed", "group read failed");
                        }
                        Response::Groups(vec![])
                    }
                    Request::RegisterTunnel(registration)
                    | Request::PrepareControlledTunnelPublication(registration)
                        if registration.id == self.service.id
                            && registration.display_name == self.service.name
                            && registration.host == "127.0.0.1"
                            && registration.port == self.endpoint.port
                            && registration.control_capability.as_ref()
                                == Some(&self.endpoint.capability) =>
                    {
                        state.calls.push("publish");
                        state.after_registration = true;
                        if state.reject_publication {
                            return rejected("tunnel_limit", "tunnel registration limit reached");
                        }
                        let tunnel = TunnelRecord {
                            endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                            owner_app: app_id.into(),
                            id: registration.id,
                            display_name: registration.display_name,
                            transport: registration.transport,
                            host: registration.host,
                            port: registration.port,
                            allowed: vec![],
                        };
                        if preparing {
                            state.reserved = Some(tunnel.clone());
                            Response::PreparedTunnelPublication(PreparedTunnelPublication {
                                generation: self.generation.clone(),
                                lease: self.lease.clone(),
                                admission_timeout_ms: 5_000,
                                tunnel,
                            })
                        } else {
                            state.tunnel = Some(tunnel.clone());
                            Response::Tunnel(tunnel)
                        }
                    }
                    Request::RegisterResource(registration)
                        if registration.id == resource_id
                            && registration.kind == ResourceKind::KeyValue =>
                    {
                        state.calls.push("register-resource");
                        Response::Resource(ResourceRecord {
                            key: ResourceKey {
                                app_id: app_id.into(),
                                resource_id,
                            },
                            display_name: registration.display_name,
                            kind: registration.kind,
                            public_key: "fixture-local-resource".into(),
                            metadata: registration.metadata,
                        })
                    }
                    Request::KvPut {
                        resource_id: requested,
                        key,
                        value,
                    } if requested == resource_id && key == "service" => {
                        let Ok(record) = serde_json::from_slice::<HostRecord>(&value) else {
                            state.calls.push("unexpected");
                            return rejected("fixture_record", "invalid local publication");
                        };
                        if record.service_id != self.service.id
                            || record.account_id != "account-a"
                            || record.device_id != "device-a"
                        {
                            state.calls.push("unexpected");
                            return rejected("fixture_identity", "unexpected local publication");
                        }
                        state.calls.push("publish-record");
                        state.records.push(record);
                        Response::Applied
                    }
                    Request::ListResources => {
                        state.calls.push("resources");
                        if state.fail_read == Some("resources") {
                            return rejected("fixture_resources_failed", "resource read failed");
                        }
                        Response::Resources(vec![ResourceRecord {
                            key: ResourceKey {
                                app_id: app_id.into(),
                                resource_id: "remote-record".into(),
                            },
                            display_name: "Available remote shell".into(),
                            kind: ResourceKind::KeyValue,
                            public_key: "fixture-remote-resource".into(),
                            metadata: BTreeMap::new(),
                        }])
                    }
                    Request::KvGet { resource_id, key }
                        if resource_id == "remote-record" && key == "service" =>
                    {
                        state.calls.push("record");
                        Response::Value(Some(serde_json::to_vec(&self.remote).unwrap()))
                    }
                    Request::ListTunnels => {
                        state.calls.push("tunnels");
                        if state.reject_tunnel_listing {
                            return rejected(
                                "response_limit",
                                "tunnel list response exceeds IPC list budget",
                            );
                        }
                        Response::Tunnels(state.tunnel.iter().cloned().collect())
                    }
                    Request::RemoveControlledTunnel {
                        tunnel_id,
                        control_capability,
                        retirement: Some(retirement),
                    } if tunnel_id == self.service.id
                        && control_capability == self.endpoint.capability
                        && retirement.resource_id == resource_id
                        && retirement.key == "service" =>
                    {
                        let Ok(record) = serde_json::from_slice::<HostRecord>(&retirement.value)
                        else {
                            state.calls.push("unexpected");
                            return rejected("fixture_retirement", "invalid retirement record");
                        };
                        if record.active
                            || record.service_id != self.service.id
                            || record.account_id != "account-a"
                            || record.device_id != "device-a"
                        {
                            state.calls.push("unexpected");
                            return rejected("fixture_retirement", "wrong retirement identity");
                        }
                        if state.tunnel.is_none() {
                            // Same current Provider behavior for an unattached failed
                            // claim: acknowledge absence without inventing a directory write.
                            state.calls.push("retire-unattached");
                            return Response::Applied;
                        }
                        state.calls.push("retire-owned");
                        state.retirements.push(tunnel_id);
                        state.records.push(record);
                        state.tunnel = None;
                        Response::Applied
                    }
                    _ => {
                        state.calls.push("unexpected");
                        rejected("unexpected_fixture_request", "unexpected fixture request")
                    }
                }
            }
        }

        // These are fixture transports. Connect admission uses the real UI reducer,
        // but its injected terminal effect never starts a process or remote session.
        for restore_requested in [true, false] {
            std::fs::create_dir_all(".tmp").unwrap();
            let root = tempfile::Builder::new()
                .prefix("ssh-publication-discovery-")
                .tempdir_in(".tmp")
                .unwrap();
            let owner = loaded().owner.unwrap();
            let local_endpoint = HostEndpoint {
                port: 2222,
                capability: ControlCapability::from_hex(&"c5".repeat(32)).unwrap(),
            };
            let service = ServiceConfig {
                terminal_protocol: None,
                id: format!(
                    "local-{}",
                    root.path().file_name().unwrap().to_string_lossy()
                ),
                name: "Retained local shell".into(),
                host: "127.0.0.1".into(),
                port: local_endpoint.port,
                group_ids: vec![],
                enabled: true,
                owner: Some(owner.clone()),
            };
            let saved = serde_json::to_vec_pretty(&serde_json::json!({
                "services": [&service]
            }))
            .unwrap();
            let config = root.path().join("config.json");
            std::fs::write(&config, &saved).unwrap();
            let endpoint = root.path().join("provider.json");
            let remote = host("remote-publication-fixture", "Available remote shell");
            let fixture = Arc::new(Mutex::new(FixtureState::default()));
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let lease = HostEndpoint {
                port: listener.local_addr().unwrap().port(),
                capability: ControlCapability::from_hex(&"d6".repeat(32)).unwrap(),
            };
            let generation = format!("fixture-{}", service.id);
            let (lease_stop, mut lease_stopped) = tokio::sync::watch::channel(false);
            let lease_workers = Arc::new(LeaseWorkers::new(tokio::task::JoinSet::new()));
            let server = centeral_sdk::Server::bind(
                &endpoint,
                PublicationProvider {
                    state: fixture.clone(),
                    service: service.clone(),
                    endpoint: local_endpoint.clone(),
                    remote: remote.clone(),
                    lease: lease.clone(),
                    generation: generation.clone(),
                    lease_stop: lease_stop.clone(),
                    lease_workers: lease_workers.clone(),
                },
            )
            .await
            .unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let mut servers = tokio::task::JoinSet::new();
            servers.spawn(server.run_until(async {
                let _ = stopped.await;
            }));
            let mut engine =
                SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
            let lease_fixture = fixture.clone();
            let lease_id = service.id.clone();
            lease_workers.lock().await.spawn(async move {
                if *lease_stopped.borrow() { return Ok(()); }
                tokio::select! {
                    _ = lease_stopped.changed() => Ok(()),
                    result = async {
                        let (mut socket, _) = listener.accept().await?;
                        let mut capability = [0; 32];
                        socket.read_exact(&mut capability).await?;
                        if capability != *lease.capability.as_bytes() {
                            return Err(std::io::Error::other("wrong fixture lease capability"));
                        }
                        {
                            let mut observed = lease_fixture.lock().unwrap();
                            let reserved = observed.reserved.take().ok_or_else(||
                                std::io::Error::other("fixture lease attached before reservation"))?;
                            observed.tunnel = Some(reserved);
                            observed.lease_attached = true;
                        }
                        write_publication_lease_message(&mut socket, &PublicationLeaseMessage::Ready {
                            generation, tunnel_id: lease_id,
                        }).await?;
                        let mut byte = [0];
                        if socket.read(&mut byte).await? != 0 {
                            return Err(std::io::Error::other("unexpected fixture lifetime payload"));
                        }
                        Ok::<(), std::io::Error>(())
                    } => result,
                }
            });

            // Always retire this unique fixture's publication and join its server,
            // including when an assertion fails or the exercise reaches its deadline.
            let exercise = tokio::time::timeout(
                Duration::from_secs(15),
                AssertUnwindSafe(async {
                    fixture.lock().unwrap().next_load(true, None);
                    let data =
                        load_with_engine(&mut engine, restore_requested, async { Ok(()) }, || {
                            std::future::ready(Ok(local_endpoint.clone()))
                        })
                        .await
                        .expect("local publication failure must not block healthy discovery");
                    assert!(data.online && !data.restored_services && data.retry_local_host);
                    assert_eq!(data.services.as_slice(), std::slice::from_ref(&service));
                    assert_eq!(data.owner.as_ref(), Some(&owner));
                    assert_eq!(data.hosts.as_slice(), std::slice::from_ref(&remote));
                    assert_eq!(data.publication_notices.report.as_ref().unwrap().len(), 1);
                    let publication_error = data.publication_notices.report.as_ref().unwrap()[0].clone();
                    assert!(publication_error.starts_with("Could not publish shells:"));
                    assert!(publication_error.contains("tunnel registration limit reached"),
                        "unexpected publication feedback: {publication_error}");
                    assert_eq!(
                        snapshot(&fixture).calls,
                        ["groups", "publish", "groups", "resources", "record"]
                    );
                    assert_eq!(std::fs::read(&config).unwrap(), saved);
                    let (mut state, boot_task) = boot();
                    drop(boot_task);
                    drop(update(&mut state, Message::Loaded(Ok(data))));
                    assert!(state.online && state.services_known && state.restore_pending);
                    assert!(!state.busy && !state.initial_loading);
                    assert_eq!(
                        feedback_identity(&state).1.as_slice(),
                        std::slice::from_ref(&publication_error)
                    );
                    let mut connected = false;
                    drop(update_with_connect(
                        &mut state,
                        Message::Connect(host_key(&remote), owner.clone()),
                        |request, _| {
                            assert_eq!(request.host, remote);
                            assert_eq!(request.owner, owner);
                            connected = true;
                            Task::none()
                        },
                    ));
                    assert!(connected);
                    let request = state.terminal_request;
                    let action_error = "Unrelated terminal action failure";
                    drop(update(
                        &mut state,
                        Message::Connected {
                            request,
                            result: Err(action_error.into()),
                        },
                    ));

                    for failed in ["groups", "resources"] {
                        fixture.lock().unwrap().next_load(true, Some(failed));
                        let error = load_with_engine(
                            &mut engine,
                            state.restore_pending,
                            async { Ok(()) },
                            || std::future::ready(Ok(local_endpoint.clone())),
                        )
                        .await
                        .expect_err("a later Provider read failure must remain a failure");
                        let prefix = if failed == "groups" {
                            "Could not load access groups:"
                        } else {
                            "Could not discover shells:"
                        };
                        assert!(error.message.starts_with(prefix));
                        assert_eq!(
                            error.publication_notices.as_ref().and_then(|update| update.report.as_deref()),
                            Some(std::slice::from_ref(&publication_error))
                        );
                        drop(update(&mut state, Message::Loaded(Err(error))));
                        assert!(!state.online && state.restore_pending && !state.busy);
                        assert_eq!(state.current_owner.as_ref(), Some(&owner));
                        assert_eq!(state.services.as_slice(), std::slice::from_ref(&service));
                        assert_eq!(state.error.as_deref(), Some(action_error));
                        let feedback = feedback_identity(&state).1;
                        assert_eq!(
                            feedback
                                .iter()
                                .filter(|message| message.contains("Could not publish shells:"))
                                .count(),
                            1
                        );
                        assert!(feedback.iter().any(|message| message.starts_with(prefix)));
                        assert_eq!(
                            snapshot(&fixture).calls,
                            if failed == "groups" {
                                vec!["groups", "retire-unattached", "publish", "groups"]
                            } else {
                                vec!["groups", "retire-unattached", "publish", "groups", "resources"]
                            }
                        );
                        assert_eq!(std::fs::read(&config).unwrap(), saved);
                    }

                    // Publication now succeeds; a subsequent failed read must carry
                    // Some([]), clearing only the resolved publication warning.
                    fixture.lock().unwrap().next_load(false, Some("groups"));
                    let error = load_with_engine(
                        &mut engine,
                        state.restore_pending,
                        async { Ok(()) },
                        || std::future::ready(Ok(local_endpoint.clone())),
                    )
                    .await
                    .expect_err("group failure after successful restoration remains visible");
                    assert!(error.message.starts_with("Could not load access groups:"));
                    assert_eq!(error.publication_notices.as_ref().and_then(|update| update.report.as_deref()), Some(&[][..]));
                    drop(update(&mut state, Message::Loaded(Err(error))));
                    assert!(state.publication_notices.is_empty());
                    assert_eq!(state.error.as_deref(), Some(action_error));
                    assert!(!state.online && state.restore_pending);
                    {
                        let observed = snapshot(&fixture);
                        assert!(observed.tunnel.is_some());
                        assert!(observed.lease_attached, "success requires the real owned lifetime handshake");
                        assert_eq!(observed.records.len(), 1);
                        assert!(observed.records[0].active);
                        assert!(observed.retirements.is_empty());
                    }
                    assert_eq!(std::fs::read(&config).unwrap(), saved);

                    fixture.lock().unwrap().next_load(false, None);
                    let data = load_with_engine(
                        &mut engine,
                        state.restore_pending,
                        async { Ok(()) },
                        || std::future::ready(Ok(local_endpoint.clone())),
                    )
                    .await
                    .expect("the settled publication and healthy discovery must recover");
                    assert!(data.restored_services && !data.retry_local_host);
                    drop(update(&mut state, Message::Loaded(Ok(data))));
                    assert!(state.online && !state.busy && !state.restore_pending);
                    assert_eq!(state.current_owner.as_ref(), Some(&owner));
                    assert_eq!(state.services.as_slice(), std::slice::from_ref(&service));
                    assert_eq!(state.hosts.as_slice(), std::slice::from_ref(&remote));
                    assert!(state.publication_notices.is_empty() && state.refresh_error.is_none());
                    assert_eq!(state.error.as_deref(), Some(action_error));
                    assert_eq!(feedback_identity(&state).1, [action_error.to_owned()]);
                    assert!(!snapshot(&fixture).calls.contains(&"publish"));
                    assert!(!snapshot(&fixture).calls.contains(&"unexpected"));
                    assert_eq!(std::fs::read(&config).unwrap(), saved);

                    // This phase begins with a confirmed, current-generation
                    // publication. The first ListTunnels call is the restoration
                    // hint, not a failed RegisterTunnel retry.
                    let settled = snapshot(&fixture);
                    assert!(settled.tunnel.is_some());
                    assert_eq!(settled.records.len(), 1);
                    assert!(settled.records[0].active && settled.retirements.is_empty());
                    for requested in [false, true] {
                        fixture.lock().unwrap().next_probe(true, None);
                        let mut starts = 0;
                        let data = load_with_engine(
                            &mut engine,
                            requested,
                            async { Ok(()) },
                            || {
                                starts += 1;
                                std::future::ready(Ok(HostEndpoint {
                                    port: local_endpoint.port + 1,
                                    ..local_endpoint.clone()
                                }))
                            },
                        )
                        .await
                        .expect("unknown local publication state must not block remote discovery");
                        assert_eq!(starts, 0, "an unknown state cannot authorize a replacement host");
                        assert!(data.online && !data.restored_services && data.retry_local_host);
                        assert!(data.publication_notices.report.is_none());
                        let LocalStateNotice::Failed(notice) = &data.publication_notices.local_state else {
                            panic!("the local state failure must have its own typed notice");
                        };
                        assert!(notice.starts_with("Could not check local shells:"));
                        assert!(notice.contains("tunnel list response exceeds IPC list budget"));
                        let check_warning = notice.clone();
                        assert_eq!(data.owner.as_ref(), Some(&owner));
                        assert_eq!(data.hosts.as_slice(), std::slice::from_ref(&remote));
                        assert_eq!(data.services.as_slice(), std::slice::from_ref(&service));
                        assert_eq!(
                            snapshot(&fixture).calls,
                            ["tunnels", "groups", "resources", "record"]
                        );
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        assert!(state.online && state.restore_pending && !state.busy);
                        assert_eq!(state.local_state_notice.as_deref(), Some(check_warning.as_str()));
                        assert_eq!(state.error.as_deref(), Some(action_error));
                        assert_eq!(
                            feedback_identity(&state).1.iter().filter(|notice| *notice == &check_warning).count(),
                            1
                        );
                        let mut connected = false;
                        drop(update_with_connect(
                            &mut state,
                            Message::Connect(host_key(&remote), owner.clone()),
                            |request, _| {
                                assert_eq!(request.host, remote);
                                assert_eq!(request.owner, owner);
                                connected = true;
                                Task::none()
                            },
                        ));
                        assert!(connected, "healthy remote Connect remains eligible");
                        let request = state.terminal_request;
                        drop(update(
                            &mut state,
                            Message::Connected { request, result: Err(action_error.into()) },
                        ));
                        let observed = snapshot(&fixture);
                        assert_eq!(serde_json::to_value(&observed.tunnel).unwrap(), serde_json::to_value(&settled.tunnel).unwrap());
                        assert_eq!(serde_json::to_value(&observed.records).unwrap(), serde_json::to_value(&settled.records).unwrap());
                        assert!(observed.retirements.is_empty());
                        assert_eq!(std::fs::read(&config).unwrap(), saved);
                    }

                    let check_warning = state.local_state_notice.clone().unwrap();
                    for (requested, failed) in [(false, "groups"), (true, "resources")] {
                        fixture.lock().unwrap().next_probe(true, Some(failed));
                        let mut starts = 0;
                        let error = load_with_engine(
                            &mut engine,
                            requested,
                            async { Ok(()) },
                            || {
                                starts += 1;
                                std::future::ready(Ok(local_endpoint.clone()))
                            },
                        )
                        .await
                        .expect_err("a genuine downstream read failure must remain a failure");
                        assert_eq!(starts, 0);
                        let prefix = if failed == "groups" {
                            "Could not load access groups:"
                        } else {
                            "Could not discover shells:"
                        };
                        assert!(error.message.starts_with(prefix));
                        let notices = error.publication_notices.as_ref().unwrap();
                        assert!(notices.report.is_none());
                        assert!(matches!(&notices.local_state, LocalStateNotice::Failed(notice) if notice == &check_warning));
                        drop(update(&mut state, Message::Loaded(Err(error))));
                        assert!(!state.online && state.restore_pending && !state.busy);
                        assert_eq!(state.local_state_notice.as_deref(), Some(check_warning.as_str()));
                        assert_eq!(state.error.as_deref(), Some(action_error));
                        assert!(feedback_identity(&state).1.iter().any(|message| message.starts_with(prefix)));
                        assert_eq!(
                            snapshot(&fixture).calls,
                            if failed == "groups" { vec!["tunnels", "groups"] }
                            else { vec!["tunnels", "groups", "resources"] }
                        );
                        assert_eq!(std::fs::read(&config).unwrap(), saved);
                    }

                    // The authoritative presence check now succeeds, but discovery
                    // still fails. Clear only the resolved check notice.
                    fixture.lock().unwrap().next_probe(false, Some("groups"));
                    let error = load_with_engine(&mut engine, false, async { Ok(()) }, unexpected_host_start)
                    .await
                    .expect_err("the independent group error remains visible");
                    assert!(error.publication_notices.as_ref().unwrap().report.is_none());
                    assert!(matches!(error.publication_notices.as_ref().unwrap().local_state, LocalStateNotice::Cleared));
                    drop(update(&mut state, Message::Loaded(Err(error))));
                    assert!(state.local_state_notice.is_none());
                    assert!(!state.online && state.restore_pending);
                    assert_eq!(state.error.as_deref(), Some(action_error));
                    assert_eq!(snapshot(&fixture).calls, ["tunnels", "groups"]);

                    fixture.lock().unwrap().next_probe(false, None);
                    let data = load_with_engine(
                        &mut engine, state.restore_pending, async { Ok(()) },
                        || std::future::ready(Ok(local_endpoint.clone())),
                    ).await.expect("a genuinely observed presence permits the normal retry to settle");
                    assert!(data.restored_services && !data.retry_local_host);
                    drop(update(&mut state, Message::Loaded(Ok(data))));
                    assert!(state.online && !state.restore_pending && state.local_state_notice.is_none());
                    assert!(state.refresh_error.is_none());
                    assert_eq!(state.error.as_deref(), Some(action_error));
                    assert_eq!(snapshot(&fixture).calls, ["tunnels", "tunnels", "groups", "resources", "record"]);
                    assert_eq!(std::fs::read(&config).unwrap(), saved);

                    // A complete report for mixed ownership contains a valid
                    // warning that the eligible-subset presence check cannot erase.
                    let foreign = ServiceConfig {
                        id: format!("foreign-{}", service.id),
                        name: "Shell owned by another account".into(),
                        owner: Some(ServiceOwner {
                            account_id: "another-account".into(),
                            device_id: "another-device".into(),
                        }),
                        ..service.clone()
                    };
                    let mixed_root = root.path().join("mixed");
                    std::fs::create_dir(&mixed_root).unwrap();
                    let mixed_config = mixed_root.join("config.json");
                    let mixed_saved = serde_json::to_vec_pretty(&serde_json::json!({
                        "services": [&service, &foreign]
                    })).unwrap();
                    std::fs::write(&mixed_config, &mixed_saved).unwrap();
                    let mut mixed_engine = SshEngine::open_with_endpoint(mixed_root, endpoint.clone()).unwrap();
                    fixture.lock().unwrap().next_probe(false, None);
                    let data = load_with_engine(&mut mixed_engine, true, async { Ok(()) }, || {
                        std::future::ready(Ok(local_endpoint.clone()))
                    }).await.expect("mixed-owner restoration reports its excluded shell");
                    let mixed_report = data.publication_notices.report.as_ref().unwrap().clone();
                    assert_eq!(mixed_report.len(), 1);
                    assert!(mixed_report[0].contains(&foreign.id));
                    let (mut mixed_state, boot_task) = boot();
                    drop(boot_task);
                    drop(update(&mut mixed_state, Message::Loaded(Ok(data))));
                    assert_eq!(mixed_state.publication_notices, mixed_report);

                    for failed in ["groups", "resources"] {
                        fixture.lock().unwrap().next_probe(true, None);
                        let data = load_with_engine(&mut mixed_engine, false, async { Ok(()) }, unexpected_host_start).await.expect("mixed-owner local check failure still permits remote discovery");
                        drop(update(&mut mixed_state, Message::Loaded(Ok(data))));
                        assert!(mixed_state.online && mixed_state.local_state_notice.is_some());
                        assert_eq!(mixed_state.publication_notices, mixed_report);
                        fixture.lock().unwrap().next_probe(false, Some(failed));
                        let error = load_with_engine(&mut mixed_engine, false, async { Ok(()) }, unexpected_host_start).await.expect_err("the later mixed-owner read failure remains visible");
                        let observed_update = error.publication_notices.as_ref().unwrap();
                        assert!(observed_update.report.is_none());
                        assert!(matches!(observed_update.local_state, LocalStateNotice::Cleared));
                        drop(update(&mut mixed_state, Message::Loaded(Err(error))));
                        assert!(!mixed_state.online && mixed_state.local_state_notice.is_none());
                        assert_eq!(mixed_state.publication_notices, mixed_report);
                        assert_eq!(std::fs::read(&mixed_config).unwrap(), mixed_saved);
                    }
                    drop(mixed_engine);

                    // With no eligible saved shell, a failed refresh has no local
                    // observation. A complete healthy refresh makes an old check
                    // warning inapplicable (including after the final shell removal).
                    let empty_root = root.path().join("empty");
                    std::fs::create_dir(&empty_root).unwrap();
                    std::fs::write(empty_root.join("config.json"), b"{\"services\":[]}").unwrap();
                    let mut empty_engine = SshEngine::open_with_endpoint(empty_root, endpoint.clone()).unwrap();
                    state.local_state_notice = Some(check_warning.clone());
                    fixture.lock().unwrap().next_probe(true, Some("groups"));
                    let error = load_with_engine(&mut empty_engine, false, async { Ok(()) }, unexpected_host_start).await.expect_err("group failure with no eligible shell remains a failure");
                    assert!(error.publication_notices.is_none());
                    drop(update(&mut state, Message::Loaded(Err(error))));
                    assert_eq!(state.local_state_notice.as_deref(), Some(check_warning.as_str()));
                    assert_eq!(snapshot(&fixture).calls, ["groups"]);
                    fixture.lock().unwrap().next_probe(true, None);
                    let data = load_with_engine(&mut empty_engine, false, async { Ok(()) }, unexpected_host_start).await.expect("healthy refresh with no eligible shell clears an inapplicable check warning");
                    assert!(!data.restored_services && !data.retry_local_host);
                    drop(update(&mut state, Message::Loaded(Ok(data))));
                    assert!(state.online && state.local_state_notice.is_none());
                    assert_eq!(snapshot(&fixture).calls, ["groups", "resources", "record"]);
                    drop(empty_engine);
                    let observed = snapshot(&fixture);
                    assert_eq!(serde_json::to_value(&observed.tunnel).unwrap(), serde_json::to_value(&settled.tunnel).unwrap());
                    assert_eq!(serde_json::to_value(&observed.records).unwrap(), serde_json::to_value(&settled.records).unwrap());
                    assert!(observed.retirements.is_empty());
                    assert_eq!(std::fs::read(&config).unwrap(), saved);
                })
                .catch_unwind(),
            )
            .await;

            fixture
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .next_load(false, None);
            let cleanup =
                tokio::time::timeout(Duration::from_secs(5), engine.remove_service(&service.id))
                    .await;
            drop(engine);
            // Also runs after a panic/timeout before the lease was ever attached.
            let lease_shutdown = stop_fixture_lease(&lease_stop, &lease_workers).await;
            let _ = stop.send(());
            let shutdown = tokio::time::timeout(Duration::from_secs(3), servers.join_next()).await;
            if shutdown.is_err() {
                servers.abort_all();
                let _ = tokio::time::timeout(Duration::from_secs(3), async {
                    while servers.join_next().await.is_some() {}
                })
                .await;
            }
            let mut cleanup_errors = Vec::new();
            if let Err(error) = lease_shutdown {
                cleanup_errors.push(error);
            }
            if !lease_workers.lock().await.is_empty() {
                cleanup_errors.push("owned fixture lease was not joined".into());
            }
            match cleanup {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    cleanup_errors.push(format!("owned publication cleanup: {error}"))
                }
                Err(error) => {
                    cleanup_errors.push(format!("owned publication cleanup timed out: {error}"))
                }
            }
            match shutdown {
                Ok(Some(Ok(Ok(())))) => {}
                result => cleanup_errors.push(format!("owned fixture normal shutdown: {result:?}")),
            }
            if !servers.is_empty() {
                cleanup_errors.push("owned fixture server was not joined".into());
            }
            let observed = snapshot(&fixture);
            if observed.retirements != [service.id.clone()] {
                cleanup_errors
                    .push("exact owned publication retirement was not observed once".into());
            }
            if observed.tunnel.is_some() || observed.calls.contains(&"unexpected") {
                cleanup_errors.push(
                    "fixture publication remains or cleanup made an unexpected request".into(),
                );
            }
            match exercise {
                Ok(Ok(())) => assert!(cleanup_errors.is_empty(), "{cleanup_errors:?}"),
                Ok(Err(panic)) => {
                    if !cleanup_errors.is_empty() {
                        let primary = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("non-string exercise panic");
                        panic!("exercise: {primary}; cleanup: {cleanup_errors:?}");
                    }
                    std::panic::resume_unwind(panic);
                }
                Err(error) => panic!(
                    "owned publication/discovery exercise timed out: {error}; cleanup: {cleanup_errors:?}"
                ),
            }
        }
    }

    #[test]
    fn unobserved_publication_state_keeps_previous_warning() {
        let (mut state, boot_task) = boot();
        drop(boot_task);
        let mut previous = loaded();
        previous.publication_notices.report = Some(vec!["Earlier publication failure".into()]);
        previous.restored_services = false;
        previous.retry_local_host = true;
        drop(update(&mut state, Message::Loaded(Ok(previous))));
        let error = LoadFailure::from("Current account lookup failed");
        assert!(error.publication_notices.is_none());
        drop(update(&mut state, Message::Loaded(Err(error))));
        assert_eq!(state.publication_notices, ["Earlier publication failure"]);
        assert!(state.restore_pending && !state.online && !state.busy);
        assert_eq!(
            feedback_identity(&state).1,
            [
                "Current account lookup failed",
                "Earlier publication failure"
            ]
        );
    }
    fn loaded() -> Loaded {
        Loaded {
            hosts: vec![],
            services: vec![],
            groups: vec![],
            online: true,
            restored_services: true,
            retry_local_host: false,
            owner: Some(ServiceOwner {
                account_id: "account-a".into(),
                device_id: "device-a".into(),
            }),
            publication_notices: PublicationNoticeUpdate {
                report: Some(vec![]),
                local_state: LocalStateNotice::Unobserved,
            },
        }
    }

    #[test]
    fn pending_remote_cleanup_can_exit_only_after_local_join_and_blocks_new_work() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert_eq!(update(&mut state, Message::CloseLocally).units(), 0);
        let window = iced::window::Id::unique();
        let _ = update_with_effects(
            &mut state,
            Message::WindowCloseRequested(window),
            |_, _| Task::none(),
            Task::none,
        );
        let task = update_with_effects(
            &mut state,
            Message::ShutdownFinished(Ok(ShutdownCompletion::LocalClosed {
                registration_error: "old Provider generation is unavailable".into(),
            })),
            |_, _| Task::none(),
            || panic!("completion cannot retry itself"),
        );
        assert_eq!(task.units(), 0);
        assert!(state.shutdown_pending.is_some() && state.busy && !state.shutdown_started);
        for backwards in [false, true] {
            let focus = update_with_effects(
                &mut state,
                Message::MoveFocus(backwards),
                |_, _| panic!("keyboard focus cannot start a terminal"),
                || panic!("keyboard focus cannot retry cleanup"),
            );
            assert!(
                focus.units() > 0,
                "Tab and Shift-Tab must reach cleanup actions"
            );
            assert!(state.shutdown_pending.is_some() && state.busy && !state.shutdown_started);
        }
        let _ = update_with_effects(
            &mut state,
            Message::Add,
            |_, _| panic!("pending cleanup cannot start another terminal"),
            || panic!("no automatic retry"),
        );
        assert!(!state.creating);
        assert!(update(&mut state, Message::CloseLocally).units() > 0);
        let mut retried = false;
        let _ = update_with_effects(
            &mut state,
            Message::RetryShutdown,
            |_, _| Task::none(),
            || {
                retried = true;
                Task::none()
            },
        );
        assert!(retried && state.shutdown_started && state.shutdown_pending.is_none());
        assert_eq!(update(&mut state, Message::CloseLocally).units(), 0);
    }

    #[tokio::test]
    async fn local_host_start_failure_keeps_remote_discovery_and_provider_errors_distinct() {
        use centeral_sdk::protocol::{
            AppRecord, ConnectionPolicy, DeviceRecord, Request, ResourceKey, ResourceKind,
            ResourceRecord, Response,
        };
        use std::sync::{Arc, Mutex};

        struct DiscoveryProvider {
            failure: Option<&'static str>,
            calls: Arc<Mutex<Vec<&'static str>>>,
            remote: HostRecord,
        }
        impl centeral_sdk::Handler for DiscoveryProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                assert_eq!(app_id, centeralssh_core::APP_ID);
                match request {
                    Request::Ping => Response::Pong,
                    Request::RegisterApp(app) => Response::App(AppRecord {
                        id: app_id.into(),
                        display_name: app.display_name,
                        protocols: app.protocols,
                    }),
                    Request::GetIdentity => Response::Identity {
                        public_key: "account-a".into(),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    Request::ListDevices => Response::Devices(vec![DeviceRecord {
                        id: "device-a".into(),
                        name: "Local device".into(),
                        platform: "fixture".into(),
                        added_at: 0,
                        last_seen_at: 0,
                        current: true,
                        revoked: false,
                    }]),
                    Request::ListGroups => {
                        self.calls.lock().unwrap().push("groups");
                        if self.failure == Some("groups") {
                            return Response::Error {
                                code: "fixture_groups_failed".into(),
                                message: "group read failed".into(),
                            };
                        }
                        Response::Groups(vec![GroupRecord {
                            id: "group-a".into(),
                            name: "Shared devices".into(),
                            members: vec![],
                            resources: vec![],
                            created_at: 0,
                        }])
                    }
                    Request::ListResources => {
                        self.calls.lock().unwrap().push("resources");
                        if self.failure == Some("resources") {
                            return Response::Error {
                                code: "fixture_resources_failed".into(),
                                message: "resource read failed".into(),
                            };
                        }
                        Response::Resources(vec![ResourceRecord {
                            key: ResourceKey {
                                app_id: app_id.into(),
                                resource_id: "remote-record".into(),
                            },
                            display_name: "Remote shell".into(),
                            kind: ResourceKind::KeyValue,
                            public_key: "remote-resource-key".into(),
                            metadata: BTreeMap::new(),
                        }])
                    }
                    Request::KvGet { resource_id, key }
                        if resource_id == "remote-record" && key == "service" =>
                    {
                        self.calls.lock().unwrap().push("record");
                        Response::Value(Some(serde_json::to_vec(&self.remote).unwrap()))
                    }
                    _ => {
                        self.calls.lock().unwrap().push("unexpected");
                        Response::Error {
                            code: "unexpected_fixture_request".into(),
                            message: "No publication is allowed without a local host".into(),
                        }
                    }
                }
            }
        }

        // Exercise both initial restore and the automatic missing-publication retry.
        for restore_requested in [true, false] {
            for provider_failure in [None, Some("groups"), Some("resources")] {
                std::fs::create_dir_all(".tmp").unwrap();
                let root = tempfile::Builder::new()
                    .prefix("ssh-host-start-")
                    .tempdir_in(".tmp")
                    .unwrap();
                let owner = loaded().owner.unwrap();
                let service = ServiceConfig {
                    terminal_protocol: None,
                    id: format!(
                        "local-{}",
                        root.path().file_name().unwrap().to_string_lossy()
                    ),
                    name: "Retained local shell".into(),
                    host: "127.0.0.1".into(),
                    port: 2222,
                    group_ids: vec![],
                    enabled: true,
                    owner: Some(owner.clone()),
                };
                let saved =
                    serde_json::to_vec(&serde_json::json!({"services": [&service]})).unwrap();
                let config = root.path().join("config.json");
                std::fs::write(&config, &saved).unwrap();
                let endpoint = root.path().join("provider.json");
                let remote = host("remote-1", "Available remote shell");
                let calls = Arc::new(Mutex::new(Vec::new()));
                let server = centeral_sdk::Server::bind(
                    &endpoint,
                    DiscoveryProvider {
                        failure: provider_failure,
                        calls: calls.clone(),
                        remote: remote.clone(),
                    },
                )
                .await
                .unwrap();
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let mut servers = tokio::task::JoinSet::new();
                servers.spawn(server.run_until(async {
                    let _ = stopped.await;
                }));
                let mut engine =
                    SshEngine::open_with_endpoint(root.path().into(), endpoint).unwrap();
                let mut starts = 0;
                let local_failure = "could not start the local shell host: listener unavailable";
                let result = tokio::time::timeout(
                    Duration::from_secs(5),
                    load_with_engine(&mut engine, restore_requested, async { Ok(()) }, || {
                        starts += 1;
                        std::future::ready(Err(local_failure.to_owned()))
                    }),
                )
                .await;
                drop(engine);
                stop.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(3), servers.join_next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(servers.is_empty());
                assert_eq!(starts, 1);
                assert_eq!(std::fs::read(&config).unwrap(), saved);
                let calls = calls.lock().unwrap().clone();
                assert!(!calls.contains(&"unexpected"), "{calls:?}");
                let result = result.expect("the owned discovery fixture must complete");
                let (mut state, _) = boot();
                match provider_failure {
                    None => {
                        let data = result.expect("local hosting must not block remote discovery");
                        assert_eq!(calls, ["groups", "resources", "record"]);
                        assert_eq!(data.hosts.as_slice(), std::slice::from_ref(&remote));
                        assert_eq!(data.groups[0].id, "group-a");
                        assert_eq!(data.services, [service]);
                        assert_eq!(data.owner, Some(owner.clone()));
                        assert!(data.online && !data.restored_services && data.retry_local_host);
                        assert_eq!(
                            data.publication_notices.report.as_deref(),
                            Some(&[local_failure.to_owned()][..])
                        );
                        drop(update(&mut state, Message::Loaded(Ok(data))));
                        assert!(state.online && state.restore_pending && !state.busy);
                        let mut connected = false;
                        drop(update_with_connect(
                            &mut state,
                            Message::Connect(host_key(&remote), owner),
                            |_, _| {
                                connected = true;
                                Task::none()
                            },
                        ));
                        assert!(connected, "the discovered remote shell must remain usable");
                    }
                    Some(failed) => {
                        let error =
                            result.expect_err("Provider read failures must remain failures");
                        let prefix = if failed == "groups" {
                            assert_eq!(calls, ["groups"]);
                            "Could not load access groups:"
                        } else {
                            assert_eq!(calls, ["groups", "resources"]);
                            "Could not discover shells:"
                        };
                        assert!(error.message.starts_with(prefix), "{}", error.message);
                        assert!(!error.local_host_failure);
                        assert_eq!(error.services.as_deref(), Some([service].as_slice()));
                        drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                        drop(update(&mut state, Message::Loaded(Err(error))));
                        assert!(!state.online && state.restore_pending);
                        assert!(state.refresh_error.as_deref().unwrap().starts_with(prefix));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn stopped_local_host_is_settled_without_marking_provider_offline() {
        assert!(
            settle_host_health(Ok(()), async {
                panic!("a running host must not trigger shutdown or publication retirement")
            })
            .await
            .is_ok()
        );

        let mut retired = false;
        let notice = settle_host_health(Err("listener failed".into()), async {
            retired = true;
            Ok(ShutdownCompletion::Complete)
        })
        .await
        .unwrap_err();
        assert!(retired, "a stopped host must run the owned cleanup path");
        assert!(notice.contains("listener failed"));
        let (mut state, _) = boot();
        let remote = host("remote-1", "Remote shell");
        let remote_key = host_key(&remote);
        let mut initial = loaded();
        initial.hosts = vec![remote.clone()];
        let _ = update(&mut state, Message::Loaded(Ok(initial)));
        assert!(
            !state.restore_pending,
            "begin from an already restored host"
        );
        let mut data = loaded();
        data.hosts = vec![remote.clone()];
        data.restored_services = false;
        data.retry_local_host = true;
        data.publication_notices.report = Some(vec![notice.clone()]);
        let data = saved_publication_result(data, vec![]);
        let data =
            saved_publication_result(data, vec![notice.clone(), "Earlier skipped shell".into()]);
        let _ = update(&mut state, Message::Saved(Ok(data)));
        assert!(state.online && !state.busy && state.restore_pending);
        assert_eq!(
            state.publication_notices,
            vec![notice, "Earlier skipped shell".into()]
        );
        assert!(state.error.is_none() && state.refresh_error.is_none());
        // A later read-only load cannot erase the retry needed for a retained,
        // still-confirmed publication whose exact retirement failed.
        let mut read_only = loaded();
        read_only.hosts = vec![remote.clone()];
        read_only.restored_services = false;
        let _ = update(&mut state, Message::Loaded(Ok(read_only)));
        assert!(state.restore_pending);

        let _ = update(&mut state, Message::Select(remote_key.clone()));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Name("Retained draft".into()));
        let owner = state.current_owner.clone();
        // Dropping this unpolled task performs no publication or host work.
        let _ = update(&mut state, Message::Save);
        assert!(state.busy && state.creating);
        let failure =
            LoadFailure::from("local host cleanup remains unconfirmed").with_local_host_failure();
        let _ = update(&mut state, Message::Saved(Err(failure)));
        assert!(state.online && !state.busy && state.restore_pending);
        assert!(state.creating && state.name == "Retained draft");
        assert_eq!(state.current_owner, owner);
        assert_eq!(state.selected.as_ref(), Some(&remote_key));
        assert_eq!(
            state.hosts.iter().map(host_key).collect::<Vec<_>>(),
            vec![remote_key.clone()]
        );
        assert!(state.error.as_deref().unwrap().contains("unconfirmed"));
        let mut connected = None;
        let _ = update_with_connect(
            &mut state,
            Message::Connect(remote_key.clone(), loaded().owner.unwrap()),
            |host, _| {
                connected = Some(host_key(&host.host));
                Task::none()
            },
        );
        assert_eq!(
            connected,
            Some(remote_key),
            "remote connection remains eligible"
        );

        for cleanup in [
            Ok(ShutdownCompletion::LocalClosed {
                registration_error: "retirement unconfirmed".into(),
            }),
            Err("host join unconfirmed".into()),
        ] {
            let notice = settle_host_health(Err("listener failed".into()), async { cleanup })
                .await
                .unwrap_err();
            assert!(notice.contains("listener failed") && notice.contains("unconfirmed"));
        }
    }

    #[test]
    fn skipped_foreign_shells_are_visible_without_marking_provider_offline() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.publication_notices.report = Some(vec![
            "Saved shell legacy-a belongs to another account.".into(),
        ]);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        assert!(state.online && !state.busy && !state.restore_pending);
        assert_eq!(
            Some(&state.publication_notices),
            data.publication_notices.report.as_ref()
        );
        assert!(state.error.is_none() && state.refresh_error.is_none());
        let _ = update(&mut state, Message::Add);
        assert!(
            state.creating,
            "an unrelated saved owner must not block a new current-account draft"
        );
    }

    #[test]
    fn exposure_draft_keeps_its_account_and_rejects_turnover() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        let original = state.draft_owner.clone();
        let id = state.draft_service_id.clone();
        let mut replacement = loaded();
        replacement.owner.as_mut().unwrap().account_id = "account-b".into();
        let _ = update(&mut state, Message::Loaded(Ok(replacement)));
        let _ = update(&mut state, Message::Save);
        assert_eq!(state.draft_owner, original);
        assert_eq!(state.draft_service_id, id);
        assert!(!state.busy && state.creating);
        assert!(state.error.as_deref().unwrap().contains("account changed"));
    }

    #[test]
    fn shell_account_confirmation_keeps_exact_target_across_refresh() {
        use futures::FutureExt;
        use iced::advanced::widget::operation::Outcome;
        use iced::keyboard::{self as keys, key};

        type TestUi<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;

        fn apply_task(ui: &mut TestUi<'_>, renderer: &iced::Renderer, task: Task<Message>) {
            let Some(mut actions) = iced_runtime::task::into_stream(task) else {
                return;
            };
            while let Some(action) = actions
                .next()
                .now_or_never()
                .expect("account review must not await external work")
            {
                let iced_runtime::Action::Widget(mut operation) = action else {
                    panic!("account review must only emit widget operations");
                };
                loop {
                    ui.operate(renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        Outcome::None | Outcome::Some(()) => break,
                    }
                }
            }
        }

        fn press_enter(ui: &mut TestUi<'_>, renderer: &mut iced::Renderer) -> Vec<Message> {
            let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(key::Named::Enter),
                modified_key: keys::Key::Named(key::Named::Enter),
                physical_key: key::Physical::Code(key::Code::Enter),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            let mut messages = Vec::new();
            let _ = ui.update(
                &[event],
                iced::mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages
        }

        let mut renderer = futures::executor::block_on(
            <iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ),
        )
        .expect("the existing CPU renderer supports headless widget tests");
        for changed_account in [false, true] {
            let (mut state, _) = boot();
            let mut data = loaded();
            data.services.push(ServiceConfig {
                terminal_protocol: None,
                id: "legacy".into(),
                name: "Saved".into(),
                host: "127.0.0.1".into(),
                port: 1234,
                group_ids: vec![],
                enabled: true,
                owner: None,
            });
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let size = Size::new(state.width, 760.0);
            let mut ui = TestUi::build(
                view(&state),
                size,
                iced_runtime::user_interface::Cache::default(),
                &mut renderer,
            );
            apply_task(
                &mut ui,
                &renderer,
                keyboard::focus(review_account_focus_id(
                    &data.services[0],
                    data.owner.as_ref(),
                )),
            );
            let mut messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(
                messages.as_slice(),
                [Message::ReviewAccount(id)] if id == "legacy"
            ));
            let cache = ui.into_cache();
            let review = update(&mut state, messages.pop().unwrap());
            let mut ui = TestUi::build(view(&state), size, cache, &mut renderer);

            // The originating row disappeared: the retained tree alone cannot
            // activate a control until the actual transition task restores focus.
            assert!(press_enter(&mut ui, &mut renderer).is_empty());
            apply_task(&mut ui, &renderer, review);
            let mut messages = press_enter(&mut ui, &mut renderer);
            assert!(matches!(messages.as_slice(), [Message::Cancel]));
            drop(ui);
            let _ = update(&mut state, messages.pop().unwrap());
            assert!(state.account_confirmation.is_none());
            assert!(!state.busy);
            assert!(state.services[0].owner.is_none());

            let _ = update(&mut state, Message::ReviewAccount("legacy".into()));
            let captured = state.account_confirmation.clone().unwrap();
            if changed_account {
                data.owner.as_mut().unwrap().device_id = "replacement-device".into();
            } else {
                data.services[0].name = "Changed while reviewing".into();
            }
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let _ = update(&mut state, Message::ConfirmAccount);
            assert!(!state.busy);
            assert_eq!(
                state.account_confirmation.as_ref().unwrap().service,
                captured.service
            );
            assert_eq!(
                state.account_confirmation.as_ref().unwrap().owner,
                captured.owner
            );
            assert!(state.error.as_deref().unwrap().contains("changed"));
            let _ = update(&mut state, Message::Cancel);
            assert!(state.account_confirmation.is_none());
        }
    }

    #[test]
    fn failed_publication_keeps_identity_available_for_explicit_confirmation() {
        let (mut state, _) = boot();
        let service = ServiceConfig {
            terminal_protocol: None,
            id: "legacy".into(),
            name: "Saved".into(),
            host: "127.0.0.1".into(),
            port: 1234,
            group_ids: vec![],
            enabled: false,
            owner: None,
        };
        let owner = loaded().owner;
        let failure = LoadFailure::from("Account confirmation required")
            .with_services(std::slice::from_ref(&service))
            .with_owner(owner.clone());
        let _ = update(&mut state, Message::Loaded(Err(failure)));
        let _ = update(&mut state, Message::ReviewAccount(service.id.clone()));
        assert!(!state.online && !state.busy);
        assert_eq!(
            state.account_confirmation.as_ref().unwrap().owner,
            owner.unwrap()
        );
        assert!(!state.account_confirmation.as_ref().unwrap().service.enabled);
        assert!(state.account_confirmation.as_ref().unwrap().matches(&state));
    }

    #[test]
    fn window_close_waits_for_admitted_work_and_starts_one_cleanup() {
        let (mut state, _) = boot();
        let window = iced::window::Id::unique();
        let _ = update_with_effects(
            &mut state,
            Message::WindowCloseRequested(window),
            |_, _| panic!("close must not open a terminal"),
            || panic!("load is still owned"),
        );
        let _ = update_with_effects(
            &mut state,
            Message::Add,
            |_, _| panic!("closing must reject navigation"),
            || panic!("load is still owned"),
        );
        assert!(!state.creating && !state.shutdown_started);
        let mut stopped = 0;
        let _ = update_with_effects(
            &mut state,
            Message::Loaded(Ok(loaded())),
            |_, _| panic!("load does not open a terminal"),
            || {
                stopped += 1;
                Task::none()
            },
        );
        assert_eq!(stopped, 1);
        assert!(state.shutdown_started && state.busy);
        let _ = update_with_effects(
            &mut state,
            Message::WindowCloseRequested(window),
            |_, _| panic!("close must not open a terminal"),
            || panic!("cleanup already started"),
        );
        let task = update_with_effects(
            &mut state,
            Message::ShutdownFinished(Ok(ShutdownCompletion::Complete)),
            |_, _| panic!("cleanup must not open a terminal"),
            || panic!("cleanup already settled"),
        );
        assert!(
            task.units() > 0,
            "only acknowledged cleanup may request the actual window close"
        );
    }

    #[test]
    fn failed_window_cleanup_stays_blocked_until_explicit_unconfirmed_exit() {
        let (mut state, _) = boot();
        let mut data = loaded();
        let target = host("shell", "Remote");
        let target_key = host_key(&target);
        data.hosts.push(target);
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let mut admitted = false;
        let _ = update_with_effects(
            &mut state,
            Message::Connect(target_key.clone(), loaded().owner.unwrap()),
            |_, _| {
                admitted = true;
                Task::none()
            },
            || panic!("ordinary connect cannot request shutdown"),
        );
        assert!(
            admitted,
            "the target must be actionable before cleanup fails"
        );
        let _ = update(
            &mut state,
            Message::Connected {
                request: 1,
                result: Ok("test terminal request".into()),
            },
        );
        assert_eq!(
            update(&mut state, Message::ExitWithoutConfirmedCleanup).units(),
            0
        );
        let window = iced::window::Id::unique();
        let _ = update_with_effects(
            &mut state,
            Message::WindowCloseRequested(window),
            |_, _| panic!("closing must not open a terminal"),
            Task::none,
        );
        assert_eq!(
            update(&mut state, Message::ExitWithoutConfirmedCleanup).units(),
            0
        );
        let original = "owned process-group authority was lost before cleanup";
        let task = update_with_effects(
            &mut state,
            Message::ShutdownFinished(Err(original.into())),
            |_, _| panic!("failure cannot open a terminal"),
            || panic!("completion cannot restart cleanup"),
        );
        assert_eq!(task.units(), 0);
        assert_eq!(state.close_requested, Some(window));
        assert!(state.busy && !state.shutdown_started && state.shutdown_pending.is_none());
        for message in [
            Message::WindowCloseRequested(window),
            Message::WindowCloseRequested(window),
            Message::Add,
            Message::Save,
            Message::Connect(target_key, loaded().owner.unwrap()),
            Message::Refresh,
            Message::Loaded(Ok(loaded())),
            Message::Connected {
                request: 0,
                result: Ok("stale completion".into()),
            },
            Message::RetryShutdown,
            Message::CloseLocally,
            Message::ShutdownFinished(Ok(ShutdownCompletion::Complete)),
        ] {
            let task = update_with_effects(
                &mut state,
                message,
                |_, _| panic!("unconfirmed cleanup must block terminals"),
                || panic!("terminal cleanup failure cannot be retried"),
            );
            assert_eq!(task.units(), 0);
            assert_eq!(state.shutdown_failed.as_deref(), Some(original));
            assert_eq!(state.close_requested, Some(window));
            assert!(state.busy && !state.shutdown_started && !state.creating);
        }
        for backwards in [false, true] {
            assert!(update(&mut state, Message::MoveFocus(backwards)).units() > 0);
        }
        assert!(update(&mut state, Message::ExitWithoutConfirmedCleanup).units() > 0);
        assert_eq!(state.shutdown_failed.as_deref(), Some(original));

        // Registration-only failure keeps its separate, already-joined local-close route.
        let (mut registration, _) = boot();
        let _ = update(&mut registration, Message::Loaded(Ok(loaded())));
        let _ = update_with_effects(
            &mut registration,
            Message::WindowCloseRequested(window),
            |_, _| Task::none(),
            Task::none,
        );
        let _ = update_with_effects(
            &mut registration,
            Message::ShutdownFinished(Ok(ShutdownCompletion::LocalClosed {
                registration_error: "registration unavailable".into(),
            })),
            |_, _| Task::none(),
            Task::none,
        );
        assert_eq!(
            update(&mut registration, Message::ExitWithoutConfirmedCleanup).units(),
            0
        );
        assert!(registration.shutdown_failed.is_none());
        assert!(update(&mut registration, Message::CloseLocally).units() > 0);
    }

    #[test]
    fn invalid_name_preserves_connectivity_and_allows_a_corrected_retry() {
        for online in [false, true] {
            let (mut state, _) = boot();
            let _ = update(&mut state, Message::Loaded(Ok(loaded())));
            let _ = update(&mut state, Message::Add);
            let invalid = format!("{}x", "\u{00e9}".repeat(128));
            let _ = update(&mut state, Message::Name(invalid.clone()));
            let _ = update(&mut state, Message::ToggleGroup("family".into(), true));
            state.online = online;
            let id = state.draft_service_id.clone();
            let restore_pending = state.restore_pending;

            let _ = update(&mut state, Message::Save);
            assert!(!state.busy);
            assert_eq!(state.online, online);
            assert_eq!(state.restore_pending, restore_pending);
            assert!(state.creating);
            assert_eq!(state.name, invalid);
            assert_eq!(state.draft_service_id, id);
            assert!(state.selected_groups.contains("family"));
            assert!(state.name_error.as_deref().unwrap().contains("256"));
            assert!(state.error.is_none());
            assert!(state.refresh_error.is_none());

            if online {
                let _ = update(&mut state, Message::Name("\u{00e9}".repeat(128)));
                let _ = update(&mut state, Message::Save);
                assert!(state.busy);
                assert!(state.name_error.is_none());
                assert!(state.error.is_none());
                assert_eq!(state.draft_service_id, id);
            }
        }
    }

    #[test]
    fn name_validation_survives_refresh_and_edits_preserve_other_failures() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Name("Shared shell".into()));
        let draft = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        let _ = update(
            &mut state,
            Message::Saved(Err("publication uncertain".into())),
        );
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Name("x".repeat(257)));
        let _ = update(&mut state, Message::Save);
        assert!(state.online && state.creating && !state.busy);
        assert!(state.name_error.as_deref().unwrap().contains("256"));
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));

        let _ = update(&mut state, Message::Refresh);
        let _ = update(
            &mut state,
            Message::Loaded(Err("Provider unavailable".into())),
        );
        assert!(state.name_error.as_deref().unwrap().contains("256"));
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
        assert_eq!(state.refresh_error.as_deref(), Some("Provider unavailable"));
        assert!(!state.online && state.restore_pending && state.creating);

        let _ = update(&mut state, Message::Name("Corrected draft".into()));
        assert!(state.name_error.is_none());
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
        assert_eq!(state.refresh_error.as_deref(), Some("Provider unavailable"));
        assert_eq!(state.name, "Corrected draft");
        assert_eq!(state.draft_service_id, draft);
        assert!(!state.online && state.restore_pending && state.creating);

        let _ = update(&mut state, Message::Cancel);
        assert!(!state.creating);
        assert!(state.name_error.is_none());
        assert_eq!(state.refresh_error.as_deref(), Some("Provider unavailable"));
    }

    #[test]
    fn cold_offline_load_keeps_local_shells_available_for_removal() {
        for message in [
            "Could not publish shells: Provider unavailable",
            "Could not load access groups: Provider unavailable",
            "Could not discover shells: Provider unavailable",
        ] {
            let (mut state, _) = boot();
            let service = ServiceConfig {
                terminal_protocol: None,
                id: "local".into(),
                name: "Saved shell".into(),
                host: "127.0.0.1".into(),
                port: 1234,
                group_ids: vec![],
                enabled: true,
                owner: None,
            };
            let failure =
                LoadFailure::from(message.to_owned()).with_services(std::slice::from_ref(&service));
            let _ = update(&mut state, Message::Loaded(Err(failure)));
            assert_eq!(state.services.as_slice(), std::slice::from_ref(&service));
            assert!(!state.online && !state.busy);
            assert!(state.restore_pending);
            assert_eq!(state.refresh_error.as_deref(), Some(message));

            let _ = update(&mut state, Message::Remove(service.id.clone()));
            assert!(state.busy, "offline removal must remain available");
            let pending = ServiceConfig {
                enabled: false,
                ..service
            };
            let failure = LoadFailure::from("Provider unavailable".to_owned())
                .with_services(std::slice::from_ref(&pending));
            let _ = update(&mut state, Message::Removed(Err(failure)));
            assert_eq!(state.services, [pending]);
            assert!(!state.busy && !state.online);
            assert!(state.notice.is_none());
            assert_eq!(state.error.as_deref(), Some("Provider unavailable"));
        }
    }

    #[test]
    fn failed_refresh_updates_local_rows_without_replacing_remote_cache() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts.push(host("remote", "Remembered shell"));
        let key = host_key(&data.hosts[0]);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Select(key.clone()));
        let _ = update(&mut state, Message::Refresh);
        let local = ServiceConfig {
            terminal_protocol: None,
            id: "local".into(),
            name: "Pending shell".into(),
            host: "127.0.0.1".into(),
            port: 1234,
            group_ids: vec![],
            enabled: true,
            owner: None,
        };
        let failure = LoadFailure::from("Discovery unavailable".to_owned())
            .with_services(std::slice::from_ref(&local));
        let _ = update(&mut state, Message::Loaded(Err(failure)));
        assert_eq!(state.services, [local]);
        assert_eq!(state.hosts, data.hosts);
        assert_eq!(state.selected, Some(key));
        assert!(!state.online && !state.busy && !state.refreshing);
        assert_eq!(
            state.refresh_error.as_deref(),
            Some("Discovery unavailable")
        );

        let remembered_services = state.services.clone();
        let _ = update(
            &mut state,
            Message::Loaded(Err("Could not open local configuration".into())),
        );
        assert_eq!(state.services, remembered_services);
        assert_eq!(state.hosts, data.hosts);
    }

    #[test]
    fn background_refresh_keeps_expose_and_home_navigation_available() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts.push(host("remote", "Remote shell"));
        let key = host_key(&data.hosts[0]);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Add);
        assert!(state.creating, "refresh must not disable opening the form");
        assert!(state.busy && state.refreshing);
        let _ = update(&mut state, Message::Name("Draft during refresh".into()));
        let draft = state.draft_service_id.clone();

        // Navigation does not admit mutations into an in-flight refresh.
        state.error = Some("previous action failed".into());
        let _ = update(&mut state, Message::Save);
        let _ = update(&mut state, Message::Remove("local".into()));
        let _ = update_with_connect(
            &mut state,
            Message::Connect(key.clone(), loaded().owner.unwrap()),
            |_, _| panic!("refresh must keep terminal actions serialized"),
        );
        assert!(state.busy && state.refreshing);
        assert_eq!(state.error.as_deref(), Some("previous action failed"));
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        assert!(state.creating);
        assert_eq!(state.draft_service_id, draft);
        assert_eq!(state.name, "Draft during refresh");

        let _ = update(&mut state, Message::Select(key));
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Home);
        assert!(
            state.selected.is_none(),
            "refresh must not block local navigation"
        );
        assert!(!state.creating);
        assert!(state.busy && state.refreshing);
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        assert!(state.selected.is_none());
        assert_eq!(state.error.as_deref(), Some("previous action failed"));
        assert_eq!(state.draft_service_id, draft);
        assert_eq!(state.name, "Draft during refresh");
    }

    #[test]
    fn successful_save_shows_the_local_shell_and_replaces_terminal_feedback() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts.push(host("remote", "Remote shell"));
        let key = host_key(&data.hosts[0]);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Select(key.clone()));
        let _ = update(
            &mut state,
            Message::Connected {
                request: 0,
                result: Ok("Requested a terminal for Remote shell".into()),
            },
        );
        let _ = update(&mut state, Message::Add);
        assert!(
            state.notice.is_none(),
            "a new form must not show an old terminal result"
        );
        let _ = update(&mut state, Message::Name("Local QA shell".into()));
        let draft = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        assert_eq!(state.selected, Some(key));
        assert!(state.creating && state.busy);
        data.services.push(ServiceConfig {
            terminal_protocol: None,
            id: draft.clone(),
            name: "Local QA shell".into(),
            host: "127.0.0.1".into(),
            port: 1234,
            group_ids: vec![],
            enabled: true,
            owner: None,
        });
        let _ = update(&mut state, Message::Saved(Ok(data.clone())));
        assert!(!state.creating && !state.busy);
        assert!(
            state.selected.is_none(),
            "the completed shell must be visible on This device"
        );
        assert_eq!(state.services[0].id, draft);
        assert_eq!(state.notice.as_deref(), Some("Shell exposed."));
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        assert!(state.selected.is_none());
        assert_eq!(state.notice.as_deref(), Some("Shell exposed."));
    }

    #[test]
    fn reopening_exposure_keeps_the_active_draft_and_retry_identity() {
        let (mut state, _) = boot();
        let data = loaded();
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Name("Shared Ω shell".into()));
        let _ = update(&mut state, Message::ToggleGroup("family".into(), true));
        let draft = state.draft_service_id.clone();
        let assert_draft = |state: &State| {
            assert!(state.creating);
            assert_eq!(state.name, "Shared Ω shell");
            assert_eq!(state.selected_groups, BTreeSet::from(["family".to_owned()]));
            assert_eq!(state.draft_service_id, draft);
        };

        // The header remains visible while the form is open; activating it resumes the draft.
        let _ = update(&mut state, Message::Add);
        assert_draft(&state);
        let _ = update(&mut state, Message::Save);
        let _ = update(&mut state, Message::Add);
        assert!(state.busy && !state.refreshing);
        assert_draft(&state);

        // Publication may have saved this identity before failing. Discovery recovery is not Save.
        let _ = update(
            &mut state,
            Message::Saved(Err("publication uncertain".into())),
        );
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        assert!(state.online && !state.busy);
        let _ = update(&mut state, Message::Add);
        assert_draft(&state);
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));

        // Background refresh also leaves the header available without replacing retry ownership.
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Add);
        assert!(state.busy && state.refreshing);
        assert_draft(&state);
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let _ = update(&mut state, Message::Save);
        assert!(state.busy && !state.refreshing);
        assert_draft(&state);
    }

    #[test]
    fn failed_save_keeps_the_same_draft_without_success_feedback() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts.push(host("remote", "Remote shell"));
        let key = host_key(&data.hosts[0]);
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Select(key.clone()));
        state.notice = Some("Requested a terminal for Remote shell".into());
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Name("Keep this draft".into()));
        let _ = update(&mut state, Message::ToggleGroup("family".into(), true));
        let draft = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        let _ = update(&mut state, Message::Saved(Err("publication failed".into())));
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        assert!(state.creating);
        assert_eq!(state.selected, Some(key));
        assert_eq!(state.draft_service_id, draft);
        assert_eq!(state.name, "Keep this draft");
        assert!(state.selected_groups.contains("family"));
        assert_eq!(state.error.as_deref(), Some("publication failed"));
        assert!(state.notice.is_none());
    }

    #[test]
    fn removal_has_its_own_feedback_and_preserves_remote_selection() {
        for succeeds in [false, true] {
            let (mut state, _) = boot();
            let mut data = loaded();
            data.hosts.push(host("remote", "Remote shell"));
            let key = host_key(&data.hosts[0]);
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let _ = update(&mut state, Message::Select(key.clone()));
            state.notice = Some("Shell exposed.".into());
            let _ = update(&mut state, Message::Remove("local".into()));
            assert!(state.notice.is_none());
            let completion = if succeeds {
                Ok(data.clone())
            } else {
                Err("remove failed".into())
            };
            let _ = update(&mut state, Message::Removed(completion));
            assert!(!state.busy && !state.creating);
            assert_eq!(state.selected, Some(key.clone()));
            assert_eq!(
                state.notice.as_deref(),
                succeeds.then_some("Shell removed.")
            );
            assert_eq!(
                state.error.as_deref(),
                (!succeeds).then_some("remove failed")
            );
            let _ = update(&mut state, Message::Refresh);
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            assert_eq!(state.selected, Some(key));
            assert_eq!(
                state.notice.as_deref(),
                succeeds.then_some("Shell removed.")
            );
            assert_eq!(
                state.error.as_deref(),
                (!succeeds).then_some("remove failed")
            );
        }
    }

    #[test]
    fn form_cancel_keeps_focus_during_refresh_but_blocks_owned_operations() {
        use iced::advanced::widget::operation::{Focusable, Operation};
        use iced::advanced::widget::{Id, Tree};
        use iced::advanced::{Layout, Shell, layout, mouse};
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct FocusProbe {
            target: Option<Id>,
            enabled: Vec<Id>,
            focused: Vec<Id>,
        }
        impl Operation for FocusProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: iced::Rectangle,
                state: &mut dyn Focusable,
            ) {
                if let Some(target) = &self.target {
                    if id == Some(target) {
                        state.focus();
                    } else {
                        state.unfocus();
                    }
                }
                if let Some(id) = id {
                    self.enabled.push(id.clone());
                    if state.is_focused() {
                        self.focused.push(id.clone());
                    }
                }
            }
        }
        fn sample(
            state: &State,
            tree: &mut Tree,
            renderer: &iced::Renderer,
            focus: Option<&str>,
            enter: bool,
        ) -> (FocusProbe, Vec<Message>) {
            let mut element = view(state);
            element.as_widget().diff(tree);
            let viewport = iced::Rectangle::with_size(Size::new(state.width, 560.0));
            let node = element.as_widget_mut().layout(
                tree,
                renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut probe = FocusProbe {
                target: focus.map(|id| Id::from(id.to_owned())),
                ..FocusProbe::default()
            };
            element
                .as_widget_mut()
                .operate(tree, Layout::new(&node), renderer, &mut probe);
            let mut messages = Vec::new();
            if enter {
                let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: keys::Key::Named(key::Named::Enter),
                    modified_key: keys::Key::Named(key::Named::Enter),
                    physical_key: key::Physical::Code(key::Code::Enter),
                    location: keys::Location::Standard,
                    modifiers: keys::Modifiers::empty(),
                    text: None,
                    repeat: false,
                });
                element.as_widget_mut().update(
                    tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            (probe, messages)
        }

        let renderer = futures::executor::block_on(
            <iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ),
        )
        .expect("the existing CPU renderer supports headless widget tests");
        for width in [640.0, 1080.0] {
            for confirming in [false, true] {
                for refreshing in [false, true] {
                    let (mut state, _) = boot();
                    let mut data = loaded();
                    data.services.push(ServiceConfig {
                        terminal_protocol: None,
                        id: "legacy".into(),
                        name: "Saved shell".into(),
                        host: "127.0.0.1".into(),
                        port: 1234,
                        group_ids: vec![],
                        enabled: true,
                        owner: None,
                    });
                    let _ = update(&mut state, Message::Loaded(Ok(data)));
                    let _ = update(&mut state, Message::Resized(width));
                    let cancel = if confirming {
                        let _ = update(&mut state, Message::ReviewAccount("legacy".into()));
                        "cancel-shell-account"
                    } else {
                        let _ = update(&mut state, Message::Add);
                        let _ = update(&mut state, Message::Name("Keep this draft".into()));
                        "centeralssh-control-6:"
                    };
                    let mut tree = Tree::new(view(&state));
                    let (idle, _) = sample(&state, &mut tree, &renderer, Some(cancel), false);
                    assert_eq!(idle.focused, [Id::from(cancel)]);
                    let _ = update(
                        &mut state,
                        if refreshing {
                            Message::Refresh
                        } else if confirming {
                            Message::ConfirmAccount
                        } else {
                            Message::Save
                        },
                    );
                    assert!(state.busy);
                    assert_eq!(state.refreshing, refreshing);
                    // Rebuild the actual view without assigning focus again.
                    let (pending, messages) = sample(&state, &mut tree, &renderer, None, true);
                    if refreshing {
                        assert_eq!(pending.focused, [Id::from(cancel)]);
                        assert!(pending.enabled.contains(&Id::from(cancel)));
                        assert!(matches!(messages.as_slice(), [Message::Cancel]));
                        let _ = update(&mut state, messages.into_iter().next().unwrap());
                        assert!(state.busy && state.refreshing);
                    } else {
                        assert!(!pending.enabled.contains(&Id::from(cancel)));
                        assert!(pending.focused.is_empty());
                        assert!(messages.is_empty());
                        // A queued Cancel/Escape also cannot retire an owned save.
                        let _ = update(&mut state, Message::Cancel);
                        assert!(state.busy && !state.refreshing);
                        assert_eq!(state.account_confirmation.is_some(), confirming);
                        assert_eq!(state.creating, !confirming);
                        let _ = update(
                            &mut state,
                            if confirming {
                                Message::AccountConfirmed(Err("confirmation failed".into()))
                            } else {
                                Message::Saved(Err("save failed".into()))
                            },
                        );
                        assert!(!state.busy && !state.refreshing);
                        let (retry, messages) =
                            sample(&state, &mut tree, &renderer, Some(cancel), true);
                        assert_eq!(retry.focused, [Id::from(cancel)]);
                        assert!(matches!(messages.as_slice(), [Message::Cancel]));
                        let _ = update(&mut state, messages.into_iter().next().unwrap());
                    }
                    assert!(state.account_confirmation.is_none());
                    assert!(!state.creating);
                }
            }
        }
    }

    mod feedback_scroll_tests {
        use super::*;
        use futures::FutureExt;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Operation, Outcome, Scrollable};
        use iced::keyboard::{self as keys, key};
        use iced_runtime::user_interface::Cache;

        type Ui<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;

        #[derive(Default)]
        struct Probe {
            focused: Vec<Id>,
            controls: Vec<Id>,
            feedback: Option<(Rectangle, Rectangle, Vector)>,
            text_bounds: Vec<(Rectangle, String)>,
        }

        impl Probe {
            fn assert_paging_labels(&self, visible: bool) {
                let (feedback, _, _) = self.feedback.expect("feedback has its own viewport");
                let gutter_left = feedback.x + feedback.width + 6.0;
                let mut previous_right = gutter_left;
                for label in ["Scroll up", "Scroll down"] {
                    let bounds = self
                        .text_bounds
                        .iter()
                        .find_map(|(bounds, value)| (value == label).then_some(*bounds));
                    if visible {
                        let bounds =
                            bounds.expect("both paging labels remain at overflow endpoints");
                        assert!(bounds.width > 0.0 && bounds.height > 0.0);
                        assert!(bounds.x >= previous_right);
                        assert!(bounds.x + bounds.width <= gutter_left + FEEDBACK_CONTROLS_WIDTH);
                        assert!(bounds.y >= feedback.y);
                        assert!(bounds.y + bounds.height <= feedback.y + feedback.height);
                        previous_right = bounds.x + bounds.width;
                    } else {
                        assert!(bounds.is_none(), "fitting feedback has no paging labels");
                    }
                }
            }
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
                if id == Some(&Id::new(FEEDBACK_SCROLL_ID)) {
                    self.feedback = Some((bounds, content, translation));
                }
            }

            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
                self.text_bounds.push((bounds, value.to_owned()));
            }

            fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
                if let Some(id) = id {
                    self.controls.push(id.clone());
                    if state.is_focused() {
                        self.focused.push(id.clone());
                    }
                }
            }
        }

        struct Harness {
            renderer: iced::Renderer,
            cache: Cache,
            size: Size,
        }

        impl Harness {
            fn new(width: f32) -> Self {
                Self {
                    renderer: futures::executor::block_on(
                        <iced::Renderer as iced::advanced::renderer::Headless>::new(
                            iced::Font::default(),
                            16.0.into(),
                            Some("tiny-skia"),
                        ),
                    )
                    .expect("the existing CPU renderer supports feedback widget tests"),
                    cache: Cache::default(),
                    size: Size::new(width, 480.0),
                }
            }

            fn with_ui<T>(
                &mut self,
                state: &State,
                run: impl FnOnce(&mut Ui<'_>, &mut iced::Renderer) -> T,
            ) -> T {
                let mut ui = Ui::build(
                    view(state),
                    self.size,
                    std::mem::take(&mut self.cache),
                    &mut self.renderer,
                );
                let result = run(&mut ui, &mut self.renderer);
                self.cache = ui.into_cache();
                result
            }

            fn inspect(&mut self, state: &State) -> Probe {
                self.with_ui(state, |ui, renderer| {
                    let mut probe = Probe::default();
                    ui.operate(renderer, &mut probe);
                    probe
                })
            }

            fn apply(&mut self, state: &State, task: Task<Message>) {
                self.with_ui(state, |ui, renderer| {
                    let Some(mut actions) = iced_runtime::task::into_stream(task) else {
                        return;
                    };
                    while let Some(action) = actions
                        .next()
                        .now_or_never()
                        .expect("feedback does not await external work")
                    {
                        let iced_runtime::Action::Widget(mut operation) = action else {
                            panic!("feedback must only emit widget operations");
                        };
                        loop {
                            ui.operate(renderer, operation.as_mut());
                            match operation.finish() {
                                Outcome::Chain(next) => operation = next,
                                Outcome::None | Outcome::Some(()) => break,
                            }
                        }
                    }
                });
            }

            fn event(
                &mut self,
                state: &State,
                events: &[iced::Event],
                cursor: iced::mouse::Cursor,
            ) -> Vec<Message> {
                self.with_ui(state, |ui, renderer| {
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        events,
                        cursor,
                        renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    messages
                })
            }

            fn redraw(&mut self, state: &State) -> Vec<Message> {
                self.event(
                    state,
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    iced::mouse::Cursor::Unavailable,
                )
            }

            fn settle(&mut self, state: &mut State) -> [usize; 3] {
                let mut counts = [0; 3];
                for _ in 0..8 {
                    let messages = self.redraw(state);
                    if messages.is_empty() {
                        assert!(
                            self.redraw(state).is_empty(),
                            "settled geometry stays quiet"
                        );
                        return counts;
                    }
                    for message in messages {
                        counts[match &message {
                            Message::FeedbackContentResized(_) => 0,
                            Message::FeedbackViewportResized(_) => 1,
                            Message::FeedbackScrolled(..) => 2,
                            other => panic!("unexpected redraw work: {other:?}"),
                        }] += 1;
                        assert_eq!(update_with_feedback(state, message).units(), 0);
                    }
                }
                panic!("feedback geometry did not settle within eight redraws");
            }

            fn dispatch(&mut self, state: &mut State, message: Message) -> [usize; 3] {
                let task = update_with_feedback(state, message);
                self.apply(state, task);
                self.settle(state)
            }

            fn focus(&mut self, state: &State, id: &str) {
                self.apply(state, keyboard::focus(id.to_owned()));
                assert_eq!(self.inspect(state).focused, [Id::from(id.to_owned())]);
            }

            fn key(&mut self, state: &State, named: key::Named) -> Vec<Message> {
                self.key_with_modifiers(state, named, keys::Modifiers::empty())
            }

            fn key_with_modifiers(
                &mut self,
                state: &State,
                named: key::Named,
                modifiers: keys::Modifiers,
            ) -> Vec<Message> {
                let code = match named {
                    key::Named::Enter => key::Code::Enter,
                    key::Named::Space => key::Code::Space,
                    key::Named::Tab => key::Code::Tab,
                    _ => unreachable!(),
                };
                self.event(
                    state,
                    &[
                        iced::Event::Keyboard(keys::Event::KeyPressed {
                            key: keys::Key::Named(named),
                            modified_key: keys::Key::Named(named),
                            physical_key: key::Physical::Code(code),
                            location: keys::Location::Standard,
                            modifiers,
                            text: None,
                            repeat: false,
                        }),
                        iced::Event::Keyboard(keys::Event::KeyReleased {
                            key: keys::Key::Named(named),
                            modified_key: keys::Key::Named(named),
                            physical_key: key::Physical::Code(code),
                            location: keys::Location::Standard,
                            modifiers,
                        }),
                    ],
                    iced::mouse::Cursor::Unavailable,
                )
            }

            fn endpoint(&mut self, state: &mut State, down: bool) {
                let id = if down {
                    FEEDBACK_DOWN_ID
                } else {
                    FEEDBACK_UP_ID
                };
                self.focus(state, id);
                for _ in 0..128 {
                    if !state.feedback_scroll.can_scroll(down) {
                        self.inspect(state).assert_paging_labels(true);
                        assert!(self.key(state, key::Named::Enter).is_empty());
                        assert!(self.key(state, key::Named::Space).is_empty());
                        assert_eq!(self.inspect(state).focused, [Id::new(id)]);
                        assert!(self.key(state, key::Named::Tab).is_empty());
                        assert_ne!(self.inspect(state).focused, [Id::new(id)]);
                        assert!(!self.inspect(state).controls.contains(&Id::new(id)));
                        return;
                    }
                    let before = self.inspect(state).feedback.unwrap().2.y;
                    let messages = self.key(state, key::Named::Enter);
                    assert!(matches!(
                        messages.as_slice(),
                        [Message::ScrollFeedback(generation, value)]
                            if *generation == state.feedback_generation && *value == down
                    ));
                    for message in messages {
                        self.dispatch(state, message);
                    }
                    let (bounds, content, offset) = self.inspect(state).feedback.unwrap();
                    let extent = (content.height - bounds.height).max(0.0);
                    let expected = (before + if down { 48.0 } else { -48.0 }).clamp(0.0, extent);
                    assert!((offset.y - expected).abs() <= 1.0);
                    assert_ne!(before, offset.y, "enabled control must move actual content");
                }
                panic!("bounded feedback fixture did not reach its endpoint");
            }
        }

        fn ready(width: f32) -> State {
            let (mut state, _) = boot();
            let _ = update_with_feedback(&mut state, Message::Loaded(Ok(loaded())));
            let _ = update_with_feedback(&mut state, Message::Resized(width));
            state
        }

        #[test]
        fn fitting_feedback_disables_pointer_and_skips_tab_stops() {
            for width in [520.0, 1080.0] {
                let mut state = ready(width);
                state.notice = Some("Shell exposed.".into());
                let mut harness = Harness::new(width);
                harness.settle(&mut state);
                let probe = harness.inspect(&state);
                let (bounds, content, offset) = probe.feedback.unwrap();
                assert!(content.height <= bounds.height);
                assert_eq!(offset.y, 0.0);
                for id in [FEEDBACK_UP_ID, FEEDBACK_DOWN_ID] {
                    assert!(!probe.controls.contains(&Id::new(id)));
                }
                probe.assert_paging_labels(false);
                let gutter_center = iced::Point::new(
                    bounds.x + bounds.width + 6.0 + FEEDBACK_CONTROLS_WIDTH / 2.0,
                    bounds.center().y,
                );
                assert!(gutter_center.x < harness.size.width);
                let messages = harness.event(
                    &state,
                    &[
                        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                            iced::mouse::Button::Left,
                        )),
                        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                            iced::mouse::Button::Left,
                        )),
                    ],
                    iced::mouse::Cursor::Available(gutter_center),
                );
                assert!(
                    messages.is_empty(),
                    "the collapsed gutter cannot respond to pointer input"
                );
                let first = probe
                    .controls
                    .first()
                    .expect("normal controls remain available")
                    .clone();
                harness.apply(&state, keyboard::focus(first));
                for modifiers in [keys::Modifiers::empty(), keys::Modifiers::SHIFT] {
                    for _ in 0..=probe.controls.len() {
                        assert!(
                            harness
                                .key_with_modifiers(&state, key::Named::Tab, modifiers)
                                .is_empty()
                        );
                        let focused = harness.inspect(&state).focused;
                        assert!(!focused.is_empty());
                        assert!(!focused.contains(&Id::new(FEEDBACK_UP_ID)));
                        assert!(!focused.contains(&Id::new(FEEDBACK_DOWN_ID)));
                    }
                }
                for down in [false, true] {
                    let generation = state.feedback_generation;
                    assert_eq!(
                        update_with_feedback(&mut state, Message::ScrollFeedback(generation, down))
                            .units(),
                        0
                    );
                }
            }
        }

        #[test]
        fn replacement_cancels_held_feedback_pointer_press_without_losing_focus() {
            for width in [520.0, 1080.0] {
                let mut state = ready(width);
                let mut harness = Harness::new(width);
                harness.dispatch(
                    &mut state,
                    Message::Loaded(Err("Old recovery detail.\n".repeat(20).into())),
                );
                harness.focus(&state, FEEDBACK_DOWN_ID);
                let original = harness.inspect(&state);
                let button_bounds = original
                    .text_bounds
                    .iter()
                    .find_map(|(bounds, value)| (value == "Scroll down").then_some(*bounds))
                    .expect("overflow has a visible Scroll down button");
                let cursor = iced::mouse::Cursor::Available(button_bounds.center());
                assert!(state.feedback_scroll.can_scroll(true));
                assert_eq!(original.feedback.unwrap().2.y, 0.0);
                assert!(
                    harness
                        .event(
                            &state,
                            &[iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                                iced::mouse::Button::Left,
                            ))],
                            cursor,
                        )
                        .is_empty()
                );
                let generation = state.feedback_generation;
                let measurements = harness.dispatch(
                    &mut state,
                    Message::Loaded(Err("New recovery detail.\n".repeat(20).into())),
                );
                assert_ne!(state.feedback_generation, generation);
                assert_eq!(&measurements[..2], &[0, 0]);
                let replaced = harness.inspect(&state);
                assert_eq!(replaced.feedback.unwrap(), original.feedback.unwrap());
                assert_eq!(replaced.focused, [Id::new(FEEDBACK_DOWN_ID)]);
                assert!(state.feedback_scroll.can_scroll(true));
                assert_eq!(
                    replaced
                        .text_bounds
                        .iter()
                        .find_map(|(bounds, value)| (value == "Scroll down").then_some(*bounds)),
                    Some(button_bounds),
                );
                let released = harness.event(
                    &state,
                    &[iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                        iced::mouse::Button::Left,
                    ))],
                    cursor,
                );
                assert!(
                    released.is_empty(),
                    "a press on the old feedback must not scroll its replacement: {released:?}"
                );
                assert_eq!(harness.inspect(&state).feedback.unwrap().2.y, 0.0);
                assert_eq!(harness.inspect(&state).focused, [Id::new(FEEDBACK_DOWN_ID)]);

                let clicked = harness.event(
                    &state,
                    &[
                        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                            iced::mouse::Button::Left,
                        )),
                        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                            iced::mouse::Button::Left,
                        )),
                    ],
                    cursor,
                );
                assert!(matches!(
                    clicked.as_slice(),
                    [Message::ScrollFeedback(current, true)]
                        if *current == state.feedback_generation
                ));
                for message in clicked {
                    harness.dispatch(&mut state, message);
                }
                let after_click = harness.inspect(&state).feedback.unwrap().2.y;
                assert!(after_click > 0.0);
                assert_eq!(harness.inspect(&state).focused, [Id::new(FEEDBACK_DOWN_ID)]);
                assert!(state.feedback_scroll.can_scroll(true));
                let entered = harness.key(&state, key::Named::Enter);
                assert!(matches!(
                    entered.as_slice(),
                    [Message::ScrollFeedback(current, true)]
                        if *current == state.feedback_generation
                ));
                for message in entered {
                    harness.dispatch(&mut state, message);
                }
                assert!(harness.inspect(&state).feedback.unwrap().2.y > after_click);
                assert_eq!(harness.inspect(&state).focused, [Id::new(FEEDBACK_DOWN_ID)]);
            }
        }

        #[test]
        fn feedback_scroll_is_keyboard_reachable_and_replacement_preserves_form_focus() {
            for width in [520.0, 1080.0] {
                let mut state = ready(width);
                let _ = update_with_feedback(&mut state, Message::Add);
                let _ = update_with_feedback(&mut state, Message::Name("retained draft".into()));
                state.terminal_request = 41;
                let old = "LongUnbrokenRecoveryPathSegment".repeat(128);
                let _ = update_with_feedback(&mut state, Message::Loaded(Err(old.clone().into())));
                let mut harness = Harness::new(width);
                harness.settle(&mut state);
                let first = harness.inspect(&state);
                first.assert_paging_labels(true);
                assert!(!first.controls.contains(&Id::new(FEEDBACK_UP_ID)));
                assert!(first.controls.contains(&Id::new(FEEDBACK_DOWN_ID)));
                let (bounds, content, offset) = first.feedback.unwrap();
                assert!(bounds.y >= 0.0 && bounds.y + bounds.height <= harness.size.height);
                assert!(
                    bounds.height > 0.0 && bounds.height <= 64.0 && content.height > bounds.height
                );
                assert_eq!(offset.y, 0.0);
                let error_bounds = first
                    .text_bounds
                    .iter()
                    .find_map(|(bounds, value)| (value == &old).then_some(*bounds))
                    .unwrap();
                assert!(error_bounds.width > 0.0 && error_bounds.x >= bounds.x);
                assert!(error_bounds.x + error_bounds.width < bounds.x + bounds.width - 10.0);

                harness.focus(&state, FEEDBACK_DOWN_ID);
                let generation = state.feedback_generation;
                for resized_width in [if width == 520.0 { 1080.0 } else { 520.0 }, width] {
                    harness.size.width = resized_width;
                    let task = update_with_feedback(&mut state, Message::Resized(resized_width));
                    harness.apply(&state, task);
                    assert_eq!(
                        harness.inspect(&state).focused,
                        [Id::new(FEEDBACK_DOWN_ID)],
                        "retained dimensions keep paging focus before resize measurement"
                    );
                    harness.settle(&mut state);
                    let resized = harness.inspect(&state);
                    resized.assert_paging_labels(true);
                    assert_eq!(resized.focused, [Id::new(FEEDBACK_DOWN_ID)]);
                    assert_eq!(state.feedback_generation, generation);
                }

                harness.endpoint(&mut state, true);
                let bottom = harness.inspect(&state).feedback.unwrap();
                assert!(bottom.2.y > 0.0 && bottom.2.y + bottom.0.height >= bottom.1.height - 1.0);
                harness.endpoint(&mut state, false);
                assert_eq!(harness.inspect(&state).feedback.unwrap().2.y, 0.0);

                harness.focus(&state, "shell-name");
                let generation = state.feedback_generation;
                harness.dispatch(&mut state, Message::ScrollFeedback(generation, true));
                assert!(harness.inspect(&state).feedback.unwrap().2.y > 0.0);
                let replacement =
                    "New discovery failure; read this recovery instruction first.\n".repeat(32);
                harness.dispatch(&mut state, Message::Loaded(Err(replacement.clone().into())));
                let reset = harness.inspect(&state);
                assert_eq!(reset.feedback.unwrap().2.y, 0.0);
                assert_eq!(reset.focused, [Id::new("shell-name")]);

                let generation = state.feedback_generation;
                harness.dispatch(&mut state, Message::ScrollFeedback(generation, true));
                assert!(harness.inspect(&state).feedback.unwrap().2.y > 0.0);
                let terminal_error = "The current terminal exited with status 7.\n".repeat(16);
                harness.dispatch(
                    &mut state,
                    Message::TerminalExited {
                        request: 41,
                        result: Err(terminal_error.clone()),
                    },
                );
                let reset = harness.inspect(&state);
                assert_eq!(reset.feedback.unwrap().2.y, 0.0);
                assert_eq!(reset.focused, [Id::new("shell-name")]);
                assert_eq!(state.error.as_deref(), Some(terminal_error.as_str()));
                assert_eq!(state.refresh_error.as_deref(), Some(replacement.as_str()));
                assert!(state.creating);
                assert_eq!(state.name, "retained draft");
            }
        }

        #[test]
        fn feedback_measurements_follow_wrapping_and_reject_stale_scroll_work() {
            let mut state = ready(1080.0);
            state.notice = Some("A readable status sentence. ".repeat(12));
            let mut harness = Harness::new(1080.0);
            harness.settle(&mut state);
            assert!(!state.feedback_scroll.can_scroll(true));
            let wide = harness.inspect(&state);
            wide.assert_paging_labels(false);
            let feedback_width = wide.feedback.unwrap().0.width;
            harness.size.width = 520.0;
            let resized = harness.dispatch(&mut state, Message::Resized(520.0));
            assert!(resized[0] > 0);
            assert!(state.feedback_scroll.can_scroll(true));
            harness.inspect(&state).assert_paging_labels(true);
            let generation = state.feedback_generation;
            harness.dispatch(&mut state, Message::ScrollFeedback(generation, true));
            assert!(harness.inspect(&state).feedback.unwrap().2.y > 0.0);
            harness.size.width = 1080.0;
            harness.dispatch(&mut state, Message::Resized(1080.0));
            assert!(!state.feedback_scroll.can_scroll(true));
            assert!(!state.feedback_scroll.can_scroll(false));
            let fitting = harness.inspect(&state);
            fitting.assert_paging_labels(false);
            assert_eq!(fitting.feedback.unwrap().0.width, feedback_width);

            harness.dispatch(&mut state, Message::Add);
            harness.dispatch(
                &mut state,
                Message::Loaded(Err("Old recovery detail.\n".repeat(20).into())),
            );
            let overflowing = harness.inspect(&state);
            overflowing.assert_paging_labels(true);
            assert_eq!(
                overflowing.feedback.unwrap().0.width,
                feedback_width,
                "paging visibility must not alter feedback wrapping width"
            );
            let generation = state.feedback_generation;
            harness.dispatch(&mut state, Message::ScrollFeedback(generation, true));
            let content_height = state.feedback_scroll.content_height;
            let viewport_height = state.feedback_scroll.viewport_height;
            assert!(harness.inspect(&state).feedback.unwrap().2.y > 0.0);
            let changed = harness.dispatch(
                &mut state,
                Message::Loaded(Err("New recovery detail.\n".repeat(20).into())),
            );
            assert_eq!(
                changed[0], 0,
                "equal-size text must not depend on a resize callback"
            );
            assert_eq!(changed[1], 0);
            assert_eq!(state.feedback_scroll.content_height, content_height);
            assert_eq!(state.feedback_scroll.viewport_height, viewport_height);
            assert_eq!(state.feedback_scroll.y, 0.0);
            for message in [
                Message::FeedbackScrolled(generation, 48.0),
                Message::ScrollFeedback(generation, true),
            ] {
                assert_eq!(update_with_feedback(&mut state, message).units(), 0);
                assert_eq!(state.feedback_scroll.y, 0.0);
                assert_eq!(harness.inspect(&state).feedback.unwrap().2.y, 0.0);
            }
            assert!(!state.feedback_scroll.can_scroll(false));
            assert!(state.feedback_scroll.can_scroll(true));

            let generation = state.feedback_generation;
            harness.dispatch(&mut state, Message::ScrollFeedback(generation, true));
            harness.dispatch(&mut state, Message::Loaded(Ok(loaded())));
            assert!(!has_feedback(&state));
            assert_eq!(harness.inspect(&state).feedback.unwrap().2.y, 0.0);
            for message in [
                Message::FeedbackScrolled(generation, 48.0),
                Message::ScrollFeedback(generation, true),
            ] {
                assert_eq!(update_with_feedback(&mut state, message).units(), 0);
                assert_eq!(state.feedback_scroll.y, 0.0);
            }
            assert!(!state.feedback_scroll.can_scroll(false));
            assert!(!state.feedback_scroll.can_scroll(true));
        }

        #[test]
        fn feedback_equal_size_replacement_accepts_pending_geometry_measurements() {
            let mut state = ready(520.0);
            let _ = update_with_feedback(
                &mut state,
                Message::Loaded(Err("Old recovery detail.\n".repeat(20).into())),
            );
            let mut harness = Harness::new(520.0);
            let pending = harness.redraw(&state);
            assert!(
                pending
                    .iter()
                    .any(|message| matches!(message, Message::FeedbackContentResized(_)))
            );
            assert!(
                pending
                    .iter()
                    .any(|message| matches!(message, Message::FeedbackViewportResized(_)))
            );
            let task = update_with_feedback(
                &mut state,
                Message::Loaded(Err("New recovery detail.\n".repeat(20).into())),
            );
            harness.apply(&state, task);
            for message in pending {
                assert_eq!(update_with_feedback(&mut state, message).units(), 0);
            }
            let changed = harness.settle(&mut state);
            assert_eq!(changed[0], 0);
            assert_eq!(changed[1], 0);
            assert!(state.feedback_scroll.can_scroll(true));
            assert!(!state.feedback_scroll.can_scroll(false));
            harness.endpoint(&mut state, true);
        }
    }

    #[test]
    fn responsive_header_preserves_existing_focus_and_keyboard_activation() {
        use futures::FutureExt;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Operation, Outcome};
        use iced::keyboard::{self as keys, key};

        #[derive(Default)]
        struct Probe {
            assign_focus: Option<Id>,
            focused: Vec<Id>,
            bounds: Vec<Rectangle>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if let Some(target) = &self.assign_focus {
                    if id == Some(target) {
                        state.focus();
                    } else {
                        state.unfocus();
                    }
                }
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.focused.push(id.clone());
                    self.bounds.push(bounds);
                }
            }
        }

        let mut renderer = futures::executor::block_on(
            <iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ),
        )
        .expect("the existing CPU renderer supports headless widget tests");
        let wide = Size::new(1280.0, 800.0);
        let compact = Size::new(520.0, 480.0);
        for (initial, resized) in [(wide, compact), (compact, wide)] {
            for target in [
                None,
                Some("centeralssh-control-0:"),
                Some("centeralssh-control-1:"),
            ] {
                let (mut state, _) = boot();
                drop(update(&mut state, Message::Loaded(Ok(loaded()))));
                drop(update(&mut state, Message::Resized(initial.width)));
                let mut ui = iced_runtime::UserInterface::build(
                    view(&state),
                    initial,
                    iced_runtime::user_interface::Cache::default(),
                    &mut renderer,
                );
                let expected: Vec<Id> = target.into_iter().map(Id::new).collect();
                let mut focused = Probe {
                    assign_focus: target.map(Id::new),
                    ..Probe::default()
                };
                ui.operate(&renderer, &mut focused);
                assert_eq!(focused.focused, expected);
                let mut cache = ui.into_cache();

                for size in [resized, initial] {
                    let resize = update(&mut state, Message::Resized(size.width));
                    let mut ui = iced_runtime::UserInterface::build(
                        view(&state),
                        size,
                        cache,
                        &mut renderer,
                    );
                    // Do not assign focus after rebuilding: the actual cached
                    // widget state must survive, including an unfocused window.
                    let mut before = Probe::default();
                    ui.operate(&renderer, &mut before);
                    assert_eq!(
                        before.focused, expected,
                        "header focus changed at {initial:?} -> {size:?}, target {target:?}"
                    );
                    let mut actions = iced_runtime::task::into_stream(resize)
                        .expect("resize reveals any existing keyboard focus");
                    while let Some(action) = actions
                        .next()
                        .now_or_never()
                        .expect("resize must not await external work")
                    {
                        let iced_runtime::Action::Widget(mut operation) = action else {
                            panic!("resize must only emit a widget operation");
                        };
                        loop {
                            ui.operate(&renderer, operation.as_mut());
                            match operation.finish() {
                                Outcome::Chain(next) => operation = next,
                                Outcome::None | Outcome::Some(()) => break,
                            }
                        }
                    }
                    let mut after = Probe::default();
                    ui.operate(&renderer, &mut after);
                    assert_eq!(after.focused, expected, "resize must not steal focus");
                    for bounds in after.bounds {
                        assert!(
                            bounds.x >= 0.0
                                && bounds.y >= 0.0
                                && bounds.width > 0.0
                                && bounds.height > 0.0
                                && bounds.x + bounds.width <= size.width
                                && bounds.y + bounds.height <= size.height,
                            "focused header control is outside {size:?}: {bounds:?}"
                        );
                    }
                    let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                        key: keys::Key::Named(key::Named::Space),
                        modified_key: keys::Key::Named(key::Named::Space),
                        physical_key: key::Physical::Code(key::Code::Space),
                        location: keys::Location::Standard,
                        modifiers: keys::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    });
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        &[event],
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    match target {
                        None => assert!(messages.is_empty()),
                        Some("centeralssh-control-0:") => {
                            assert!(matches!(messages.as_slice(), [Message::Refresh]));
                        }
                        Some("centeralssh-control-1:") => {
                            assert!(matches!(messages.as_slice(), [Message::Add]));
                        }
                        Some(_) => unreachable!("only header actions are tested"),
                    }
                    cache = ui.into_cache();
                }
            }
        }
    }

    #[test]
    fn window_resize_reveals_the_same_focused_group_in_the_actual_form() {
        use futures::FutureExt;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Operation, Outcome, Scrollable};
        use iced::{Rectangle, Vector};

        #[derive(Clone)]
        struct Control {
            id: Id,
            bounds: Rectangle,
            viewport: Rectangle,
            offset_y: f32,
        }
        impl Control {
            fn visible(&self) -> bool {
                self.bounds.y - self.offset_y >= self.viewport.y
                    && self.bounds.y - self.offset_y + self.bounds.height
                        <= self.viewport.y + self.viewport.height
            }
        }
        #[derive(Default)]
        struct Probe {
            assign_focus: Option<Id>,
            focused: Vec<Id>,
            controls: Vec<Control>,
            pending_scroll: Option<(Rectangle, Vector)>,
            ancestors: Vec<(Rectangle, Vector)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let entering = self.pending_scroll.take();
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
                _: Option<&Id>,
                bounds: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn Scrollable,
            ) {
                self.pending_scroll = Some((bounds, translation));
            }

            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if let Some(target) = &self.assign_focus {
                    if id == Some(target) {
                        state.focus();
                    } else {
                        state.unfocus();
                    }
                }
                if let Some(id) = id {
                    if state.is_focused() {
                        self.focused.push(id.clone());
                    }
                    if let [(viewport, translation)] = self.ancestors.as_slice() {
                        self.controls.push(Control {
                            id: id.clone(),
                            bounds,
                            viewport: *viewport,
                            offset_y: translation.y,
                        });
                    }
                }
            }
        }

        let mut renderer = futures::executor::block_on(
            <iced::Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ),
        )
        .expect("the existing CPU renderer supports headless widget tests");
        for width in [640.0, 1080.0] {
            let (mut state, _) = boot();
            let mut data = loaded();
            data.groups = (0..12)
                .map(|index| GroupRecord {
                    id: format!("group-{index}"),
                    name: format!("Group {index}"),
                    members: vec![],
                    resources: vec![],
                    created_at: 0,
                })
                .collect();
            let groups: Vec<Id> = data
                .groups
                .iter()
                .map(|group| Id::from(format!("share-group:{}", group.id)))
                .collect();
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let _ = update(&mut state, Message::Resized(width));
            let _ = update(&mut state, Message::Add);
            let mut ui = iced_runtime::UserInterface::build(
                view(&state),
                Size::new(width, 760.0),
                iced_runtime::user_interface::Cache::default(),
                &mut renderer,
            );
            let mut large = Probe::default();
            ui.operate(&renderer, &mut large);
            let target = large
                .controls
                .iter()
                .rfind(|control| groups.contains(&control.id) && control.visible())
                .expect("the tall form has a fully visible group control")
                .id
                .clone();
            let mut focused = Probe {
                assign_focus: Some(target.clone()),
                ..Probe::default()
            };
            ui.operate(&renderer, &mut focused);
            assert_eq!(focused.focused.as_slice(), std::slice::from_ref(&target));
            assert!(
                focused
                    .controls
                    .iter()
                    .find(|control| control.id == target)
                    .unwrap()
                    .visible()
            );

            // Preserve the real widget cache and focus across a height-only
            // resize. Observe the clipped old behavior before executing its task.
            let cache = ui.into_cache();
            let resize = update(&mut state, Message::Resized(width));
            let mut ui = iced_runtime::UserInterface::build(
                view(&state),
                Size::new(width, 480.0),
                cache,
                &mut renderer,
            );
            let mut before = Probe::default();
            ui.operate(&renderer, &mut before);
            assert_eq!(before.focused.as_slice(), std::slice::from_ref(&target));
            let clipped = before
                .controls
                .iter()
                .find(|control| control.id == target)
                .unwrap();
            assert!(
                !clipped.visible(),
                "shrinking the real viewport clips focus"
            );

            let mut actions = iced_runtime::task::into_stream(resize)
                .expect("the actual resize must reveal the existing focus");
            let mut operation_count = 0;
            while let Some(action) = actions
                .next()
                .now_or_never()
                .expect("resize focus must not await external work")
            {
                let iced_runtime::Action::Widget(mut operation) = action else {
                    panic!("resize must only emit a widget operation");
                };
                operation_count += 1;
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        Outcome::None | Outcome::Some(()) => break,
                    }
                }
            }
            assert_eq!(operation_count, 1);
            let mut after = Probe::default();
            ui.operate(&renderer, &mut after);
            assert_eq!(
                after.focused.as_slice(),
                std::slice::from_ref(&target),
                "resize must not move focus"
            );
            let revealed = after
                .controls
                .iter()
                .find(|control| control.id == target)
                .unwrap();
            assert!(revealed.visible(), "the focused checkbox must be visible");
            assert!(revealed.offset_y > clipped.offset_y, "its form must scroll");
        }
    }

    #[test]
    fn host_discovery_keeps_the_actual_form_input_tree_focused() {
        use iced::advanced::widget::{Tree, tree};
        type InputState = iced::widget::text_input::State<
            <iced::Renderer as iced::advanced::text::Renderer>::Paragraph,
        >;
        fn name_input(tree: &mut Tree) -> Option<&mut InputState> {
            if tree.tag == tree::Tag::of::<InputState>() {
                return Some(tree.state.downcast_mut::<InputState>());
            }
            tree.children.iter_mut().find_map(name_input)
        }

        for width in [640.0, 1080.0] {
            let (mut state, _) = boot();
            let _ = update(&mut state, Message::Loaded(Ok(loaded())));
            let _ = update(&mut state, Message::Resized(width));
            let _ = update(&mut state, Message::Add);
            let _ = update(&mut state, Message::Name("Draft during discovery".into()));
            let draft = state.draft_service_id.clone();
            let mut tree = Tree::new(view(&state));
            name_input(&mut tree).unwrap().focus();
            for discovered in [true, false, true] {
                let mut data = loaded();
                if discovered {
                    data.hosts.push(host("remote", "New remote shell"));
                }
                let _ = update(&mut state, Message::Refresh);
                let _ = update(&mut state, Message::Loaded(Ok(data)));
                view(&state).as_widget().diff(&mut tree);
                assert!(
                    name_input(&mut tree).unwrap().is_focused(),
                    "host arrival/removal must not replace the active form subtree"
                );
                assert!(state.creating);
                assert_eq!(state.draft_service_id, draft);
                assert_eq!(state.name, "Draft during discovery");
            }
            let _ = update(&mut state, Message::Cancel);
            view(&state).as_widget().diff(&mut tree);
            assert!(name_input(&mut tree).is_none());
            let key = host_key(&state.hosts[0]);
            let _ = update(&mut state, Message::Select(key.clone()));
            assert_eq!(state.selected, Some(key));
        }
    }

    fn host(id: &str, name: &str) -> HostRecord {
        HostRecord {
            terminal_protocol: None,
            service_id: id.into(),
            name: name.into(),
            account_id: "account".into(),
            device_id: "device".into(),
            device_name: "Remote".into(),
            tunnel_id: id.into(),
            active: true,
            updated_at: 0,
            group_ids: vec![],
        }
    }

    #[test]
    fn refresh_preserves_host_identity_when_sort_order_changes() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts = vec![host("a", "Zulu")];
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let key = host_key(&state.hosts[0]);
        let _ = update(&mut state, Message::Select(key));
        data.hosts.insert(0, host("b", "Alpha"));
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        assert_eq!(state.selected, Some(host_key(&host("a", "Zulu"))));
    }

    #[test]
    fn terminal_request_retains_local_owner_and_refuses_stale_queued_owners() {
        let remote = host("shared-service", "Remote shell");
        let key = host_key(&remote);
        let mut data = loaded();
        data.hosts = vec![remote.clone()];
        let expected = data.owner.clone().unwrap();
        let queued = Message::Connect(key.clone(), expected.clone());
        for current in [
            None,
            Some(ServiceOwner {
                account_id: "replacement-account".into(),
                ..expected.clone()
            }),
            Some(ServiceOwner {
                device_id: "replacement-device".into(),
                ..expected.clone()
            }),
        ] {
            let (mut state, _) = boot();
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let mut replacement = data.clone();
            replacement.owner = current;
            let _ = update(&mut state, Message::Loaded(Ok(replacement)));
            let request = state.terminal_request;
            let _ = update_with_connect(&mut state, queued.clone(), |_, _| {
                panic!("a queued connection must not adopt a different or unknown owner")
            });
            assert!(!state.busy);
            assert_eq!(state.terminal_request, request);
            assert!(
                state
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("Refresh remote shells")
            );
        }

        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let mut admitted = None;
        let _ = update_with_connect(&mut state, queued, |target, _| {
            admitted = Some(target);
            Task::none()
        });
        let admitted = admitted.expect("unchanged local owner must be captured");
        assert_eq!(admitted.host, remote);
        assert_eq!(admitted.owner, expected);
        state.current_owner = None;
        assert_eq!(
            admitted.owner, expected,
            "handoff keeps the initiating owner"
        );
    }

    #[test]
    fn queued_host_actions_keep_exact_identity_after_refresh_reorders_hosts() {
        for connect_action in [false, true] {
            let (mut state, _) = boot();
            let target = host("shared-service", "Original");
            let key = host_key(&target);
            let mut other_device = target.clone();
            other_device.device_id = "other-device".into();
            let mut other_account = target.clone();
            other_account.account_id = "other-account".into();
            let mut data = loaded();
            data.hosts = vec![target.clone()];
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let queued = if connect_action {
                Message::Connect(key.clone(), loaded().owner.unwrap())
            } else {
                Message::Select(key.clone())
            };
            let mut refreshed_target = target;
            refreshed_target.name = "Current name".into();
            data.hosts = vec![other_device, other_account, refreshed_target];
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let mut opened = None;
            let _ = update_with_connect(&mut state, queued, |host, _| {
                opened = Some(host);
                Task::none()
            });
            if connect_action {
                let opened = opened.expect("the captured host still exists");
                assert_eq!(host_key(&opened.host), key);
                assert_eq!(opened.host.name, "Current name");
                assert!(state.busy);
            } else {
                assert_eq!(state.selected, Some(key));
                assert!(opened.is_none());
            }
        }
    }

    #[test]
    fn queued_removed_host_actions_do_not_retarget_or_discard_a_draft() {
        for connect_action in [false, true] {
            let (mut state, _) = boot();
            let target = host("shared-service", "Removed");
            let key = host_key(&target);
            let mut replacement = target.clone();
            replacement.device_id = "different-device".into();
            let mut data = loaded();
            data.hosts = vec![target];
            let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
            let queued = if connect_action {
                Message::Connect(key, loaded().owner.unwrap())
            } else {
                Message::Select(key)
            };
            data.hosts = vec![replacement.clone()];
            let _ = update(&mut state, Message::Loaded(Ok(data)));
            let _ = update(&mut state, Message::Select(host_key(&replacement)));
            let _ = update(&mut state, Message::Add);
            let draft = state.draft_service_id.clone();
            state.error = Some("keep action failure".into());
            let _ = update_with_connect(&mut state, queued, |_, _| {
                panic!("a removed exact host must never launch a terminal")
            });
            assert_eq!(state.selected, Some(host_key(&replacement)));
            assert!(state.creating);
            assert_eq!(state.draft_service_id, draft);
            assert!(!state.busy);
            assert_eq!(state.error.as_deref(), Some("keep action failure"));
        }
    }

    #[test]
    fn refresh_failure_and_recovery_preserve_unresolved_action_errors() {
        for terminal_failure in [false, true] {
            let (mut state, _) = boot();
            let _ = update(&mut state, Message::Loaded(Ok(loaded())));
            let _ = update(&mut state, Message::Add);
            let draft = state.draft_service_id.clone();
            let failure = if terminal_failure {
                Message::Connected {
                    request: 0,
                    result: Err("terminal unavailable".into()),
                }
            } else {
                Message::Saved(Err("shell publication failed".into()))
            };
            let expected_action_error = match &failure {
                Message::Connected { .. } => "terminal unavailable",
                Message::Saved(_) => "shell publication failed",
                _ => unreachable!("only action failures are supplied"),
            };
            let _ = update(&mut state, failure);
            let action_error = state.error.clone();
            assert_eq!(action_error.as_deref(), Some(expected_action_error));
            assert!(state.refresh_error.is_none());
            let request = state.terminal_request;
            let _ = update(
                &mut state,
                Message::TerminalExited {
                    request,
                    result: Err("late terminal failure".into()),
                },
            );
            assert_eq!(state.error, action_error);
            assert_eq!(state.error.as_deref(), Some(expected_action_error));
            let _ = update(&mut state, Message::Refresh);
            let _ = update(&mut state, Message::Loaded(Err("provider offline".into())));
            assert_eq!(state.error, action_error);
            assert_eq!(state.refresh_error.as_deref(), Some("provider offline"));
            let _ = update(&mut state, Message::Refresh);
            let _ = update(&mut state, Message::Loaded(Ok(loaded())));
            assert_eq!(state.error, action_error);
            assert!(state.refresh_error.is_none());
            assert!(state.creating);
            assert_eq!(state.draft_service_id, draft);
            let completion = if terminal_failure {
                Message::Connected {
                    request: 0,
                    result: Ok("terminal requested".into()),
                }
            } else {
                Message::Saved(Ok(loaded()))
            };
            let _ = update(&mut state, completion);
            assert!(state.error.is_none());
        }

        // Observe the real event stream without opening a terminal or holding the UI busy.
        let (mut state, _) = boot();
        let target = host("terminal-service", "Remote");
        let key = host_key(&target);
        let mut data = loaded();
        data.hosts.push(target);
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let mut first = 0;
        let _ = update_with_connect(
            &mut state,
            Message::Connect(key.clone(), loaded().owner.unwrap()),
            |_, request| {
                first = request;
                Task::none()
            },
        );
        assert!(state.busy);
        let (report, completion) = futures::channel::oneshot::channel();
        let mut events = Box::pin(terminal_events(
            "Remote".into(),
            first,
            futures::future::ready(Ok(Some(completion))),
        ));
        let acknowledgement = futures::executor::block_on(events.next()).unwrap();
        let _ = update(&mut state, acknowledgement);
        assert!(!state.busy);
        assert_eq!(
            state.notice.as_deref(),
            Some("Requested a terminal for Remote")
        );
        futures::executor::block_on(async {
            assert!(futures::poll!(events.next()).is_pending());
        });
        // Provider discovery may fail while this terminal's one exit is still pending.
        let _ = update(&mut state, Message::Refresh);
        let _ = update(
            &mut state,
            Message::Loaded(Err("Provider unavailable during terminal session".into())),
        );
        assert_eq!(
            state.refresh_error.as_deref(),
            Some("Provider unavailable during terminal session")
        );
        assert!(state.error.is_none());
        report
            .send(Err("exited with exit status: 7".into()))
            .unwrap();
        let exit = futures::executor::block_on(events.next()).unwrap();
        let _ = update(&mut state, exit);
        assert_eq!(
            state.error.as_deref(),
            Some(
                "Terminal process for Remote exited with exit status: 7. Try Open Terminal again; if no window appears, check your terminal application."
            )
        );
        assert!(!state.busy && state.notice.is_none());
        assert_eq!(
            state.refresh_error.as_deref(),
            Some("Provider unavailable during terminal session")
        );
        let _ = update(&mut state, Message::Refresh);
        let mut refreshed = loaded();
        refreshed.hosts.push(host("terminal-service", "Remote"));
        let _ = update(&mut state, Message::Loaded(Ok(refreshed)));
        assert!(state.error.as_deref().unwrap().contains("exit status: 7"));
        assert!(state.refresh_error.is_none());

        let mut second = 0;
        let _ = update_with_connect(
            &mut state,
            Message::Connect(key.clone(), loaded().owner.unwrap()),
            |_, request| {
                second = request;
                Task::none()
            },
        );
        assert_ne!(first, second);
        for stale in [
            Message::Connected {
                request: first,
                result: Err("old acknowledgement".into()),
            },
            Message::TerminalExited {
                request: first,
                result: Err("old exit".into()),
            },
        ] {
            let _ = update(&mut state, stale);
            assert!(state.busy && state.error.is_none());
        }
        let _ = update(
            &mut state,
            Message::Connected {
                request: second,
                result: Ok("Requested a terminal for Remote".into()),
            },
        );
        let _ = update(
            &mut state,
            Message::TerminalExited {
                request: second,
                result: Ok(()),
            },
        );
        assert!(!state.busy && state.error.is_none());
        assert_eq!(
            state.notice.as_deref(),
            Some("Requested a terminal for Remote")
        );

        let _ = update(&mut state, Message::Refresh);
        let _ = update(
            &mut state,
            Message::Loaded(Err("host discovery unavailable".into())),
        );
        assert_eq!(
            state.refresh_error.as_deref(),
            Some("host discovery unavailable")
        );
        let _ = update(
            &mut state,
            Message::TerminalExited {
                request: first,
                result: Err("late terminal failure".into()),
            },
        );
        assert_eq!(
            state.refresh_error.as_deref(),
            Some("host discovery unavailable")
        );
        assert!(state.error.is_none());

        let mut recovered = loaded();
        recovered.hosts.push(host("terminal-service", "Remote"));
        let _ = update(&mut state, Message::Loaded(Ok(recovered)));
        assert!(state.online && state.refresh_error.is_none());
        let mut third = 0;
        let _ = update_with_connect(
            &mut state,
            Message::Connect(key, loaded().owner.unwrap()),
            |_, request| {
                third = request;
                Task::none()
            },
        );
        let window = iced::window::Id::unique();
        let _ = update_with_effects(
            &mut state,
            Message::WindowCloseRequested(window),
            |_, _| panic!("close cannot launch another terminal"),
            || panic!("the current request acknowledgement must settle first"),
        );
        let _ = update(
            &mut state,
            Message::TerminalExited {
                request: third,
                result: Err("exit during close".into()),
            },
        );
        assert!(state.busy && !state.shutdown_started && state.error.is_none());
        let mut stopped = 0;
        let _ = update_with_effects(
            &mut state,
            Message::Connected {
                request: third,
                result: Ok("Requested a terminal for Remote".into()),
            },
            |_, _| panic!("acknowledgement cannot launch another terminal"),
            || {
                stopped += 1;
                Task::none()
            },
        );
        assert_eq!(stopped, 1);
        assert!(state.shutdown_started && state.close_requested == Some(window));
    }

    #[test]
    fn refresh_only_error_clears_on_recovery_and_new_actions_own_their_errors() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Err("offline".into())));
        assert!(state.error.is_none());
        assert_eq!(state.refresh_error.as_deref(), Some("offline"));
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert!(state.error.is_none());
        assert!(state.refresh_error.is_none());
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Saved(Err("save failed".into())));
        let _ = update(&mut state, Message::Loaded(Err("offline again".into())));
        let _ = update(&mut state, Message::Save);
        assert!(
            state.error.is_none(),
            "an explicit retry replaces its own failure"
        );
        assert_eq!(state.refresh_error.as_deref(), Some("offline again"));
        let _ = update(&mut state, Message::Saved(Ok(loaded())));
        assert!(state.error.is_none());
        assert!(state.refresh_error.is_none());
        assert!(!state.creating);
    }

    #[test]
    fn local_shell_management_is_reachable_after_selecting_a_remote_host() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts = vec![host("remote", "Remote shell")];
        data.services = vec![ServiceConfig {
            terminal_protocol: None,
            id: "local".into(),
            name: "Local shell".into(),
            host: "127.0.0.1".into(),
            port: 1234,
            group_ids: vec![],
            enabled: true,
            owner: None,
        }];
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let key = host_key(&state.hosts[0]);
        let _ = update(&mut state, Message::Select(key));
        assert!(state.selected.is_some());

        let _ = update(&mut state, Message::Home);
        assert!(state.selected.is_none());
        assert!(!state.creating);
        assert_eq!(state.services[0].id, "local");
        assert_eq!(state.hosts.len(), 1);
    }

    #[test]
    fn failed_restoration_remains_pending_until_publication_succeeds() {
        let (mut state, _) = boot();
        let _ = update(
            &mut state,
            Message::Loaded(Err("Could not publish shells: Centeral unavailable".into())),
        );
        assert!(!state.online);
        assert!(state.restore_pending);

        // A successful read after another action is not publication evidence.
        let mut read_only = loaded();
        read_only.restored_services = false;
        let _ = update(&mut state, Message::Loaded(Ok(read_only)));
        assert!(state.restore_pending);

        let _ = update(&mut state, Message::Refresh);
        assert!(state.busy);
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert!(state.online);
        assert!(!state.restore_pending);
        assert!(state.error.is_none());

        let _ = update(
            &mut state,
            Message::Loaded(Err("Provider restarted".into())),
        );
        assert!(state.restore_pending);
    }

    #[test]
    fn automatic_publication_retry_keeps_the_same_unfinished_form() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Name("Shared shell".into()));
        let draft = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        let _ = update(&mut state, Message::Home);
        assert!(state.creating);
        let _ = update(
            &mut state,
            Message::Saved(Err("publication uncertain".into())),
        );
        assert!(state.restore_pending);
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert!(!state.restore_pending);
        assert!(state.creating);
        assert_eq!(state.draft_service_id, draft);
        assert_eq!(state.name, "Shared shell");
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
        assert!(state.refresh_error.is_none());
    }

    #[test]
    fn busy_mutations_cannot_replace_an_inflight_operation() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Add);
        assert!(!state.creating);
        let mut data = loaded();
        data.hosts.push(host("remote", "Remote shell"));
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        let _ = update(&mut state, Message::Add);
        let id = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        let key = host_key(&state.hosts[0]);
        let _ = update(&mut state, Message::Select(key.clone()));
        let _ = update_with_connect(
            &mut state,
            Message::Connect(key, loaded().owner.unwrap()),
            |_, _| panic!("an in-flight mutation must prevent a second terminal action"),
        );
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Home);
        let _ = update(&mut state, Message::Cancel);
        assert!(state.busy);
        assert!(state.creating);
        assert_eq!(state.draft_service_id, id);
        let _ = update(
            &mut state,
            Message::Saved(Err("publication uncertain".into())),
        );
        assert_eq!(state.draft_service_id, id);
        assert!(state.creating);
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
    }

    #[test]
    fn refresh_accepts_draft_edits_but_save_locks_the_submitted_draft() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        let draft = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Refresh);
        let _ = update(&mut state, Message::Name("Typed during refresh".into()));
        let _ = update(&mut state, Message::ToggleGroup("family".into(), true));
        assert!(state.busy && state.refreshing);
        let _ = update(&mut state, Message::Save);
        assert!(state.refreshing);
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert!(state.creating);
        assert_eq!(state.name, "Typed during refresh");
        assert!(state.selected_groups.contains("family"));
        assert_eq!(state.draft_service_id, draft);

        let _ = update(&mut state, Message::Save);
        assert!(state.busy && !state.refreshing);
        let _ = update(&mut state, Message::Name("Not the submitted name".into()));
        let _ = update(&mut state, Message::ToggleGroup("family".into(), false));
        assert_eq!(state.name, "Typed during refresh");
        assert!(state.selected_groups.contains("family"));
        assert_eq!(state.draft_service_id, draft);
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[test]
    fn linux_terminal_order_respects_x11_and_explicit_wayland_hints() {
        use std::ffi::OsStr;
        let x11 = Some(OsStr::new("x11"));
        assert!(defer_wayland_terminal(x11, None, None));
        for session in [None, Some(OsStr::new("wayland")), Some(OsStr::new("tty"))] {
            assert!(!defer_wayland_terminal(session, None, None));
        }
        for hint in [OsStr::new("wayland-0"), OsStr::new("")] {
            assert!(!defer_wayland_terminal(x11, Some(hint), None));
            assert!(!defer_wayland_terminal(x11, None, Some(hint)));
        }

        for (defer, successful, expected) in [
            (false, "foot", vec!["x-terminal-emulator", "kitty", "foot"]),
            (
                true,
                "xterm",
                vec![
                    "x-terminal-emulator",
                    "kitty",
                    "alacritty",
                    "konsole",
                    "xfce4-terminal",
                    "gnome-terminal",
                    "xterm",
                ],
            ),
            (
                true,
                "foot",
                vec![
                    "x-terminal-emulator",
                    "kitty",
                    "alacritty",
                    "konsole",
                    "xfce4-terminal",
                    "gnome-terminal",
                    "xterm",
                    "foot",
                ],
            ),
        ] {
            let mut attempted = Vec::new();
            let selected = try_linux_terminal(
                std::path::Path::new("app"),
                &target("host"),
                defer,
                |command| {
                    let program = command.get_program().to_str().unwrap().to_owned();
                    attempted.push(program.clone());
                    if program == successful {
                        Ok(program)
                    } else {
                        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                    }
                },
            )
            .unwrap();
            assert_eq!(selected, successful);
            assert_eq!(attempted, expected);
        }
    }

    fn target(service: &str) -> TerminalRequest {
        TerminalRequest {
            host: HostRecord {
                terminal_protocol: None,
                account_id: "account '$() \"quoted\"".into(),
                device_id: "device ; literal".into(),
                service_id: service.into(),
                name: "Remote shell".into(),
                device_name: "Remote device".into(),
                tunnel_id: service.into(),
                active: true,
                updated_at: 0,
                group_ids: Vec::new(),
            },
            owner: ServiceOwner {
                account_id: "local account '$() \"quoted\"".into(),
                device_id: "local device ; literal".into(),
            },
        }
    }

    #[test]
    fn linux_falls_back_with_literal_executable_and_service_arguments() {
        let executable = std::path::Path::new("app with '$() spaces");
        let service = "-option; $(printf injected) \"quoted\"";
        let key = target(service);
        let mut tried = Vec::new();
        let selected = try_linux_terminal(executable, &key, false, |command| {
            let program = command.get_program().to_string_lossy().into_owned();
            tried.push(program.clone());
            if program != "kitty" {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            let arguments = command.get_args().collect::<Vec<_>>();
            assert_eq!(
                arguments,
                vec![
                    std::ffi::OsStr::new("--"),
                    executable.as_os_str(),
                    std::ffi::OsStr::new("connect"),
                    std::ffi::OsStr::new("--account-id"),
                    std::ffi::OsStr::new(&key.host.account_id),
                    std::ffi::OsStr::new("--device-id"),
                    std::ffi::OsStr::new(&key.host.device_id),
                    std::ffi::OsStr::new("--local-account-id"),
                    std::ffi::OsStr::new(&key.owner.account_id),
                    std::ffi::OsStr::new("--local-device-id"),
                    std::ffi::OsStr::new(&key.owner.device_id),
                    std::ffi::OsStr::new("--hold-on-error"),
                    std::ffi::OsStr::new("--"),
                    std::ffi::OsStr::new(service),
                ]
            );
            assert_eq!(
                command.get_envs().count(),
                0,
                "must inherit private caller environment"
            );
            Ok(program)
        })
        .unwrap();
        assert_eq!(selected, "kitty");
        assert_eq!(tried, ["x-terminal-emulator", "kitty"]);
    }

    #[test]
    fn no_linux_terminal_reports_actionable_attempts() {
        let error =
            try_linux_terminal::<()>(std::path::Path::new("app"), &target("host"), false, |_| {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            })
            .unwrap_err();
        assert!(error.contains("Install Kitty"));
        for (program, _) in LINUX_TERMINALS {
            assert!(error.contains(program));
        }
    }

    #[test]
    fn native_console_argv_never_interprets_an_opaque_service() {
        let executable = std::path::Path::new("app with spaces");
        let service = "id; new-tab cmd.exe \"quoted\"";
        let key = target(service);
        let command = terminal_child_command(executable, &key);
        assert_eq!(command.get_program(), executable.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                std::ffi::OsStr::new("connect"),
                std::ffi::OsStr::new("--account-id"),
                std::ffi::OsStr::new(&key.host.account_id),
                std::ffi::OsStr::new("--device-id"),
                std::ffi::OsStr::new(&key.host.device_id),
                std::ffi::OsStr::new("--local-account-id"),
                std::ffi::OsStr::new(&key.owner.account_id),
                std::ffi::OsStr::new("--local-device-id"),
                std::ffi::OsStr::new(&key.owner.device_id),
                std::ffi::OsStr::new("--hold-on-error"),
                std::ffi::OsStr::new("--"),
                std::ffi::OsStr::new(service),
            ]
        );
    }

    #[test]
    fn applescript_string_escapes_backslashes_quotes_and_control_lines() {
        assert_eq!(
            applescript_string("slash\\ quote\" LF\n CR\r tab\t"),
            "\"slash\\\\ quote\\\" LF\\n CR\\r tab\\t\""
        );
        let script = macos_terminal_script(
            std::path::Path::new("App's \"$HOME\"\\path"),
            &target("id'; printf injected; #\nnext"),
            std::path::Path::new("/Users/A's $HOME/endpoint\nfile.json"),
        )
        .unwrap();
        assert!(script.starts_with("tell application \"Terminal\" to do script \""));
        assert!(!script.contains('\n'));
        assert!(script.contains(" 'connect' '--account-id' "));
        assert!(script.contains(" '--provider-endpoint' "));
    }

    #[cfg(unix)]
    #[test]
    fn shell_quoted_arguments_round_trip_without_expansion_or_extra_commands() {
        let executable = "App's \"$HOME\"\\path";
        let service = "id'; printf injected; #$(printf also_injected)\nnext";
        let endpoint = "/Users/A's $HOME/endpoint\nfile.json";
        let key = target(service);
        let script = format!(
            "set -- {}; printf '%s\\0' \"$@\"",
            terminal_shell_command(
                std::path::Path::new(executable),
                &key,
                std::path::Path::new(endpoint)
            )
            .unwrap()
        );
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success());
        let fields = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                executable.as_bytes(),
                b"connect",
                b"--account-id",
                key.host.account_id.as_bytes(),
                b"--device-id",
                key.host.device_id.as_bytes(),
                b"--provider-endpoint",
                endpoint.as_bytes(),
                b"--local-account-id",
                key.owner.account_id.as_bytes(),
                b"--local-device-id",
                key.owner.device_id.as_bytes(),
                b"--hold-on-error",
                b"--",
                service.as_bytes(),
                b""
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn macos_endpoint_probe() {
        let Some(expected) = std::env::var_os("CENTERALSSH_ENDPOINT_PROBE_EXPECTED") else {
            return;
        };
        assert_eq!(
            macos_provider_endpoint().unwrap(),
            std::path::PathBuf::from(expected)
        );
    }

    #[cfg(unix)]
    #[test]
    fn macos_launch_resolves_standard_and_overridden_endpoints_before_shell_handoff() {
        let directory = ScratchDirectory::new();
        let root = std::path::absolute(&directory.0).unwrap();
        let home = root.join("home with spaces");
        let config = root.join("config '$HOME");
        let runtime = root.join("runtime '$()");
        let cases = [
            (None, None, home.join(".config/centeral/endpoint.json")),
            (
                None,
                Some(config.clone()),
                config.join("centeral/endpoint.json"),
            ),
            (
                Some(runtime.clone()),
                Some(config.clone()),
                runtime.join("centeral/endpoint.json"),
            ),
            // Invalid XDG paths are ignored before the shell handoff.
            (
                Some(std::path::PathBuf::from("relative runtime")),
                None,
                home.join(".config/centeral/endpoint.json"),
            ),
            (
                Some(std::path::PathBuf::from("relative runtime")),
                Some(config.clone()),
                config.join("centeral/endpoint.json"),
            ),
            (
                None,
                Some(std::path::PathBuf::from("relative config")),
                home.join(".config/centeral/endpoint.json"),
            ),
        ];
        for (runtime, config, expected) in cases {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "ui::terminal_tests::macos_endpoint_probe",
                    "--nocapture",
                ])
                .current_dir(&root)
                .env_remove("XDG_RUNTIME_DIR")
                .env_remove("XDG_CONFIG_HOME")
                .env("HOME", &home)
                .env("CENTERALSSH_ENDPOINT_PROBE_EXPECTED", &expected);
            if let Some(runtime) = runtime {
                command.env("XDG_RUNTIME_DIR", runtime);
            }
            if let Some(config) = config {
                command.env("XDG_CONFIG_HOME", config);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_request_observes_success_nonzero_and_spawn_failure() {
        let mut success = tokio::process::Command::new("sh");
        success.args(["-c", "exit 0"]);
        run_terminal_request(success, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        let mut rejected = tokio::process::Command::new("sh");
        rejected.args(["-c", "exit 23"]);
        let error = run_terminal_request(rejected, std::time::Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(
            error.contains("23") && error.contains("System Settings"),
            "{error}"
        );
        let directory = ScratchDirectory::new();
        let missing = tokio::process::Command::new(directory.0.join("missing-launcher"));
        let error = run_terminal_request(missing, std::time::Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(
            error.starts_with("Could not ask Terminal to open:"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_terminal_request_times_out_and_reaps_only_its_owned_process() {
        let directory = ScratchDirectory::new();
        let marker = std::path::absolute(directory.0.join("launcher.pid")).unwrap();
        let mut command = tokio::process::Command::new("sh");
        command
            .args([
                "-c",
                "printf '%s' \"$$\" > \"$CENTERALSSH_LAUNCHER_PID\"; exec sleep 30",
            ])
            .env("CENTERALSSH_LAUNCHER_PID", &marker);
        let error = run_terminal_request(command, std::time::Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(!error.contains(";"), "owned cleanup must succeed: {error}");
        let pid: u32 = std::fs::read_to_string(marker).unwrap().parse().unwrap();
        assert!(
            !std::path::Path::new("/proc").join(pid.to_string()).exists(),
            "owned child remains alive or unreaped"
        );
    }

    #[cfg(unix)]
    struct ScratchDirectory(std::path::PathBuf);

    #[cfg(unix)]
    impl ScratchDirectory {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::path::PathBuf::from(format!(
                ".tmp/ssh-terminal-launch-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(path.join("bin")).unwrap();
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for ScratchDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn fallback_process_receives_private_xdg_wayland_dbus_and_literal_argv() {
        use std::os::unix::fs::PermissionsExt;
        let directory = ScratchDirectory::new();
        let terminal = directory.0.join("bin/kitty");
        std::fs::write(
            &terminal,
            "#!/bin/sh\nprintf '%s\\0' \"$XDG_RUNTIME_DIR\" \"$XDG_CONFIG_HOME\" \"$WAYLAND_DISPLAY\" \"$DBUS_SESSION_BUS_ADDRESS\" \"$@\" > \"$CENTERALSSH_LAUNCH_PROBE\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&terminal, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output_path = directory.0.join("argv");
        let executable = std::path::Path::new("App with $() 'quotes");
        let service = "id; printf injected\nliteral";
        let key = target(service);
        let mut child = try_linux_terminal(executable, &key, false, |mut command| {
            command
                .env("PATH", directory.0.join("bin"))
                .env("XDG_RUNTIME_DIR", "owned-runtime")
                .env("XDG_CONFIG_HOME", "owned-config")
                .env("WAYLAND_DISPLAY", "owned-wayland")
                .env("DBUS_SESSION_BUS_ADDRESS", "owned-dbus")
                .env("CENTERALSSH_LAUNCH_PROBE", &output_path)
                .spawn()
        })
        .unwrap();
        assert!(child.wait().unwrap().success());
        let output = std::fs::read(output_path).unwrap();
        let fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                b"owned-runtime".as_slice(),
                b"owned-config",
                b"owned-wayland",
                b"owned-dbus",
                b"--",
                executable.as_os_str().as_encoded_bytes(),
                b"connect",
                b"--account-id",
                key.host.account_id.as_bytes(),
                b"--device-id",
                key.host.device_id.as_bytes(),
                b"--local-account-id",
                key.owner.account_id.as_bytes(),
                b"--local-device-id",
                key.owner.device_id.as_bytes(),
                b"--hold-on-error",
                b"--",
                service.as_bytes(),
                b"",
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exited_owned_terminal_child_is_reaped_without_blocking_the_caller() {
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let id = child.id();
        let completion = reap_terminal(child).unwrap();
        let process = std::path::PathBuf::from(std::path::MAIN_SEPARATOR.to_string())
            .join("proc")
            .join(id.to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while process.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !process.exists(),
            "owned exited child must not remain a zombie"
        );
        assert_eq!(futures::executor::block_on(completion).unwrap(), Ok(()));

        let failed = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();
        let error = futures::executor::block_on(reap_terminal(failed).unwrap())
            .unwrap()
            .unwrap_err();
        assert!(error.contains("exit status: 7"), "{error}");

        let abandoned = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let abandoned_id = abandoned.id();
        drop(reap_terminal(abandoned).unwrap());
        let abandoned_process = std::path::PathBuf::from("/proc").join(abandoned_id.to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while abandoned_process.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !abandoned_process.exists(),
            "dropping UI feedback must not abandon reaping"
        );
    }
}

#[cfg(test)]
#[path = "semantics_ui_tests.rs"]
mod refresh_accessibility_regressions;
