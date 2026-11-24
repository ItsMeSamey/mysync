//! Built-in SSH workspace. A session remains owned while other pages are visible.
#![forbid(unsafe_code)]

#[path = "ssh_command.rs"]
mod command;
#[path = "ssh_host.rs"]
mod hosting;
#[path = "ssh_retirement.rs"]
mod retirement;
#[cfg(test)]
#[path = "ssh_test_support.rs"]
mod test_support;
#[cfg(test)]
pub use test_support::{cleanup_fixture_retry_count, cleanup_widget_fixture};
#[path = "command_selection.rs"]
pub mod command_selection;
#[path = "semantic_widget.rs"]
mod semantic_widget;
#[path = "ssh_access.rs"]
pub mod ssh_access;
#[path = "terminal.rs"]
mod terminal;
#[path = "terminal_access.rs"]
mod terminal_access;
#[path = "terminal_widget.rs"]
mod terminal_widget;
#[path = "ssh_transport_pty.rs"]
mod transport;

use super::super::keyboard;
use crate::app::semantics::Accessibility;
#[path = "ssh_controls.rs"]
mod controls;
pub(crate) use controls::{SemanticTarget, semantic_revision};
pub(crate) use hosting::{
    SemanticFieldTarget as HostingSemanticFieldTarget, SemanticTarget as HostingSemanticTarget,
};
pub(crate) fn hosting_semantic_revision(state: &State) -> u64 {
    hosting::semantic_revision(&state.hosting)
}
pub(crate) fn resolve_hosting_semantic(
    state: &State,
    target: HostingSemanticTarget,
) -> Option<Message> {
    if !state.visible || state.page != Page::ThisDevice {
        return None;
    }
    hosting::resolve_semantic(&state.hosting, target).map(Message::Hosting)
}
pub(crate) fn hosting_semantic_field_value<'a>(
    state: &'a State,
    target: &HostingSemanticFieldTarget,
) -> Option<&'a str> {
    if !state.visible || state.page != Page::ThisDevice {
        return None;
    }
    hosting::semantic_field_value(&state.hosting, target)
}
pub(crate) fn hosting_semantic_field_enabled(
    state: &State,
    target: &HostingSemanticFieldTarget,
) -> bool {
    state.visible
        && state.page == Page::ThisDevice
        && hosting::semantic_field_enabled(&state.hosting, target)
}
pub(crate) fn hosting_semantic_field_resolve(
    state: &State,
    target: HostingSemanticFieldTarget,
    value: String,
) -> Option<Message> {
    if !state.visible || state.page != Page::ThisDevice {
        return None;
    }
    hosting::semantic_field_resolve(&state.hosting, target, value).map(Message::Hosting)
}
use super::Context;
use centeralssh_core::{HostRecord, SshEngine};
use futures::{SinkExt, StreamExt};
use iced::widget::{Space, button, column, container, row, scrollable, text};
use iced::{Element, Length, Subscription, Task};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostKey {
    account: String,
    device: String,
    service: String,
}

impl HostKey {
    fn of(host: &HostRecord) -> Self {
        Self {
            account: host.account_id.clone(),
            device: host.device_id.clone(),
            service: host.service_id.clone(),
        }
    }

    fn control_id(&self) -> String {
        format!("ssh-host-{}-{}-{}", self.account, self.device, self.service)
    }
}

#[derive(Clone, Debug)]
pub struct Directory {
    hosts: Vec<HostRecord>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Remote,
    ThisDevice,
}

#[derive(Clone, Debug)]
pub struct ConnectIntent {
    context: Context,
    host: HostRecord,
}

/// Iced messages are cloneable, but an asynchronous ownership transfer is
/// consumable once. Copies of a completion never reattach or resettle an owner.
#[derive(Clone)]
pub struct OwnedCompletion<T>(Arc<std::sync::Mutex<Option<T>>>);

impl<T> OwnedCompletion<T> {
    fn new(value: T) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(value))))
    }

    fn take(&self) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

impl<T> std::fmt::Debug for OwnedCompletion<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnedCompletion")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct Pending {
    serial: u64,
    context: Context,
}

struct RetainedCommand {
    local_account: String,
    host: HostRecord,
    draft: command::State,
}

pub struct State {
    hosting: hosting::State,
    page: Page,
    controls_revision: Option<iced_winit::accessibility::OpaqueId>,
    context: Option<Context>,
    retiring_context: Option<Context>,
    sequence: u64,
    pending: Option<Pending>,
    needs_refresh: bool,
    hosts: Vec<HostRecord>,
    selected: Option<HostKey>,
    last_host: Option<HostRecord>,
    session: Option<Arc<transport::Session>>,
    closing: BTreeMap<u64, Arc<transport::Session>>,
    failed_cleanup: BTreeMap<u64, (Arc<transport::Session>, String)>,
    session_origins: BTreeMap<u64, Context>,
    retired_cleanup_notice: Option<String>,
    terminal: terminal::Terminal,
    command: command::State,
    last_submission: Option<String>,
    retained_commands: BTreeMap<HostKey, RetainedCommand>,
    terminal_serial: u64,
    announcements_paused: bool,
    announcement_revision: u64,
    view_epoch: u64,
    mouse_input: terminal_widget::MouseInputState,
    visible: bool,
    input_ended: bool,
    error: Option<String>,
    status: Option<String>,
    #[cfg(test)]
    cleanup_fixture: Option<test_support::CleanupFixture>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hosting: hosting::State::default(),
            page: Page::Remote,
            controls_revision: None,
            context: None,
            retiring_context: None,
            sequence: 0,
            pending: None,
            needs_refresh: false,
            hosts: Vec::new(),
            selected: None,
            last_host: None,
            session: None,
            closing: BTreeMap::new(),
            failed_cleanup: BTreeMap::new(),
            session_origins: BTreeMap::new(),
            retired_cleanup_notice: None,
            terminal: terminal::Terminal::default(),
            command: command::State::default(),
            last_submission: None,
            retained_commands: BTreeMap::new(),
            terminal_serial: 0,
            announcements_paused: true,
            announcement_revision: 0,
            view_epoch: 0,
            mouse_input: terminal_widget::MouseInputState::default(),
            visible: true,
            input_ended: false,
            error: None,
            status: None,
            #[cfg(test)]
            cleanup_fixture: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Page(Page),
    Hosting(hosting::Message),
    Refresh,
    Select(HostKey),
    Connect(ConnectIntent),
    Disconnect(u64),
    BackToShells(u64),
    Clear(u64),
    DismissError,
    RetryCleanup(Vec<u64>),
    Tick,
    Terminal(u64, u64, terminal_widget::Event),
    SemanticSelectionReady(command_selection::SelectionReady),
    SetAnnouncements(ssh_access::Scope, bool),
    CommandEdited(u64, u64, command::Message),
    SendCommand(u64, u64, u64),
    SendBlankLine(u64, u64, u64),
    FinishInput(u64, u64, u64),
    Loaded(u64, Context, Result<Directory, String>),
    Opened(
        u64,
        Context,
        HostRecord,
        OwnedCompletion<Result<Arc<transport::Session>, transport::OpenFailure>>,
    ),
    SessionEvent(u64, transport::Event),
    SessionChannelClosed(u64),
    Closed(u64, OwnedCompletion<transport::Completion>),
}

pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    let replaced = state.context != context;
    let task = controls::transition(state, false, |state| {
        set_context_controls_inner(state, context)
    });
    if replaced {
        state.controls_revision = Some(iced_winit::accessibility::OpaqueId::new());
    }
    task
}
fn set_context_controls_inner(state: &mut State, context: Option<Context>) -> Task<Message> {
    // Explicit logout/account switch discards unsent command text even when
    // a prior runtime suspension already removed the active Context.
    match &context {
        None => state.retained_commands.clear(),
        Some(context) => state
            .retained_commands
            .retain(|_, draft| draft.local_account == context.account_id),
    }
    if let Some(successor) = &context {
        archive_retired_cleanup(state, successor);
    }
    // Hosting must receive explicit None even after suspension, so an Exit
    // promotion clears any same-account draft held for an ordinary Restart.
    let hosting = hosting::set_context(&mut state.hosting, context.clone()).map(Message::Hosting);
    Task::batch([hosting, set_remote_context(state, context)])
}

pub fn suspend_context(state: &mut State) -> Task<Message> {
    controls::transition(state, false, suspend_context_controls_inner)
}
fn suspend_context_controls_inner(state: &mut State) -> Task<Message> {
    retain_current_command(state);
    let hosting = hosting::suspend_context(&mut state.hosting).map(Message::Hosting);
    Task::batch([hosting, set_remote_context(state, None)])
}

fn set_remote_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    if state.context == context {
        return Task::none();
    }
    let release = release_mouse_input(state);
    state.view_epoch = state.view_epoch.wrapping_add(1);
    if context.is_none()
        && let Some(previous) = &state.context
    {
        state.retiring_context = Some(previous.clone());
    }
    state.context = context;
    state.needs_refresh = state.context.is_some();
    state.hosts.clear();
    state.selected = None;
    state.last_host = None;
    state.input_ended = false;
    state.terminal.reset();
    command::reset(&mut state.command);
    state.last_submission = None;
    state.error = None;
    state.status = None;
    let close = state
        .session
        .take()
        .map_or_else(Task::none, |session| begin_close(state, session, false));
    Task::batch([release, close, maybe_refresh(state)])
}

fn archive_retired_cleanup(state: &mut State, successor: &Context) {
    // The parent admits a new bound Provider Context only after all feature
    // jobs and the published predecessor Provider have actually retired.
    // Keep the exact predecessor snapshot; generations can wrap.
    if state.context.is_some() {
        return;
    }
    let Some(predecessor) = &state.retiring_context else {
        return;
    };
    if predecessor == successor {
        return;
    }
    let jobs = retirement::LiveJobs {
        pending: state.pending.is_some(),
        session: state.session.is_some(),
        closing: !state.closing.is_empty(),
        hosting: !hosting::is_quiescent(&state.hosting),
    };
    let notices = retirement::retire_joined_debt(
        &mut state.failed_cleanup,
        &mut state.session_origins,
        predecessor,
        jobs,
    );
    if !notices.is_empty() {
        state.retired_cleanup_notice = Some(notices.join("\n"));
    }
    if !jobs.pending && !jobs.session && !jobs.closing && !jobs.hosting {
        state.retiring_context = None;
    }
}

pub fn is_quiescent(state: &State) -> bool {
    #[cfg(test)]
    if test_support::has_cleanup_fixture(state) {
        return false;
    }
    state.pending.is_none()
        && state.session.is_none()
        && state.closing.is_empty()
        && hosting::is_quiescent(&state.hosting)
}

pub fn shutdown_error(state: &State) -> Option<&str> {
    remote_cleanup_error(state).or_else(|| hosting::shutdown_error(&state.hosting))
}

fn remote_cleanup_error(state: &State) -> Option<&str> {
    #[cfg(test)]
    if let Some(error) = test_support::cleanup_error(state) {
        return Some(error);
    }
    state
        .failed_cleanup
        .values()
        .next()
        .map(|(_, error)| error.as_str())
}

pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    let serials = state.failed_cleanup.keys().copied().collect();
    Task::batch([
        update(state, Message::RetryCleanup(serials)),
        hosting::retry_shutdown(&mut state.hosting).map(Message::Hosting),
    ])
}

/// Navigation and parent modals release terminal focus without ending a session.
pub fn set_visible(state: &mut State, visible: bool) -> Task<Message> {
    controls::transition(state, false, |state| {
        set_visible_controls_inner(state, visible)
    })
}
fn set_visible_controls_inner(state: &mut State, visible: bool) -> Task<Message> {
    if state.visible && !visible {
        let release = release_mouse_input(state);
        state.view_epoch = state.view_epoch.wrapping_add(1);
        state.visible = false;
        state.terminal.set_focused(false);
        return Task::batch([release, drain_terminal_responses(state)]);
    }
    state.visible = visible;
    Task::none()
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    controls::transition(state, matches!(&message, Message::Loaded(..)), |state| {
        update_controls_inner(state, message)
    })
}
fn update_controls_inner(state: &mut State, message: Message) -> Task<Message> {
    let task = match message {
        Message::SemanticSelectionReady(ready) => {
            ssh_access::selection_ready(state, ready);
            Task::none()
        }
        Message::SetAnnouncements(scope, paused) => {
            ssh_access::set_announcements(state, scope, paused);
            Task::none()
        }
        Message::Page(page) => {
            let release = if state.page == Page::Remote && page != Page::Remote {
                let release = release_mouse_input(state);
                state.view_epoch = state.view_epoch.wrapping_add(1);
                release
            } else {
                Task::none()
            };
            state.page = page;
            if page != Page::Remote {
                state.terminal.set_focused(false);
                Task::batch([release, drain_terminal_responses(state)])
            } else {
                Task::none()
            }
        }
        Message::Hosting(message) => {
            hosting::update(&mut state.hosting, message).map(Message::Hosting)
        }
        Message::Refresh => {
            state.needs_refresh = true;
            Task::none()
        }
        Message::Select(key) if state.session.is_none() => {
            if state.hosts.iter().any(|host| HostKey::of(host) == key) {
                state.selected = Some(key);
            }
            Task::none()
        }
        Message::Connect(intent)
            if can_connect(state)
                && state.context.as_ref() == Some(&intent.context)
                && state.selected.as_ref() == Some(&HostKey::of(&intent.host)) =>
        {
            retain_current_command(state);
            let context = intent.context;
            let host = intent.host;
            state.sequence = state.sequence.wrapping_add(1);
            let serial = state.sequence;
            state.pending = Some(Pending {
                serial,
                context: context.clone(),
            });
            state.error = None;
            state.status = Some(format!("Connecting to {}...", host.name));
            if host.terminal_protocol.is_none() {
                state.terminal.reset_command_stream();
            } else {
                state.terminal.reset();
            }
            command::reset(&mut state.command);
            state.last_submission = None;
            state.input_ended = false;
            let (columns, rows) = state.terminal.dimensions();
            let result_context = context.clone();
            let result_host = host.clone();
            Task::perform(
                async move { open_session(serial, &context, &host, columns, rows).await },
                move |result| {
                    Message::Opened(
                        serial,
                        result_context.clone(),
                        result_host.clone(),
                        OwnedCompletion::new(result),
                    )
                },
            )
        }
        Message::Disconnect(serial) if serial == state.terminal_serial => {
            state.session.take().map_or_else(Task::none, |session| {
                state.status = Some("Closing the terminal...".into());
                begin_close(state, session, false)
            })
        }
        Message::BackToShells(serial)
            if serial == state.terminal_serial
                && state.session.is_none()
                && state.pending.is_none() =>
        {
            retain_current_command(state);
            state.last_host = None;
            state.needs_refresh = true;
            Task::none()
        }
        Message::Clear(serial) if serial == state.terminal_serial => {
            state.terminal.clear();
            drain_terminal_responses(state)
        }
        Message::Tick => {
            state.terminal.tick(std::time::Instant::now());
            drain_terminal_responses(state)
        }
        Message::DismissError => {
            state.error = None;
            Task::none()
        }
        Message::RetryCleanup(serials) => {
            #[cfg(test)]
            if let Some(task) = test_support::retry_cleanup_fixture(state) {
                return task;
            }
            let failed: Vec<_> = serials
                .into_iter()
                .filter_map(|serial| state.failed_cleanup.remove(&serial))
                .collect();
            Task::batch(
                failed
                    .into_iter()
                    .map(|(session, _)| begin_close(state, session, true)),
            )
        }
        Message::Terminal(serial, epoch, event)
            if serial == state.terminal_serial
                && epoch == state.view_epoch
                && state.visible
                && state.page == Page::Remote =>
        {
            terminal_event(state, event)
        }
        Message::CommandEdited(serial, epoch, message)
            if command_view_matches(state, serial, epoch) =>
        {
            // The local editor remains selectable/editable after disconnect;
            // only explicit Send/Finish actions can admit remote work.
            let _ = command::update(&mut state.command, message);
            Task::none()
        }
        Message::SendCommand(serial, epoch, revision)
            if command_input_matches(state, serial, epoch, revision) =>
        {
            send_command(state, revision, false)
        }
        Message::SendBlankLine(serial, epoch, revision)
            if command_input_matches(state, serial, epoch, revision) =>
        {
            send_command(state, revision, true)
        }
        Message::FinishInput(serial, epoch, revision)
            if command_input_matches(state, serial, epoch, revision)
                && command::can_finish_input(&state.command, revision) =>
        {
            let session = state.session.as_ref().expect("matched command session");
            match session.finish_input() {
                Ok(()) => {
                    state.input_ended = true;
                    state.status = Some("Input finished · Receiving remaining output…".into());
                }
                Err(error) => state.error = Some(format!("Input could not be finished: {error}")),
            }
            Task::none()
        }
        Message::Loaded(serial, context, result) => {
            if !finish_pending(state, serial, &context) {
                return Task::none();
            }
            if state.context.as_ref() == Some(&context) {
                match result {
                    Ok(directory) => {
                        state.hosts = directory.hosts;
                        if !state
                            .hosts
                            .iter()
                            .any(|host| Some(&HostKey::of(host)) == state.selected.as_ref())
                        {
                            state.selected = state.hosts.first().map(HostKey::of);
                        }
                        state.error = None;
                        state.status = None;
                    }
                    Err(error) => state.error = Some(error),
                }
            }
            Task::none()
        }
        Message::Opened(serial, context, host, result) => {
            let Some(result) = result.take() else {
                return Task::none();
            };
            match &result {
                Ok(session) => {
                    state
                        .session_origins
                        .insert(session.serial, context.clone());
                }
                Err(failure) => {
                    if let Some(session) = &failure.cleanup {
                        state
                            .session_origins
                            .insert(session.serial, context.clone());
                    }
                }
            }
            let expected = finish_pending(state, serial, &context);
            match result {
                Ok(session) if expected && state.context.as_ref() == Some(&context) => {
                    restore_retained_command(state, &context, &host);
                    state.status = Some(format!(
                        "{} · Connected to {}",
                        session_mode_label(session.mode()),
                        host.name
                    ));
                    state.last_host = Some(host);
                    state.terminal_serial = serial;
                    state.session = Some(session);
                    Task::none()
                }
                Ok(session) => begin_close(state, session, false),
                Err(failure) => {
                    if expected && state.context.as_ref() == Some(&context) {
                        state.error = Some(failure.message);
                        state.status = None;
                    }
                    failure
                        .cleanup
                        .map_or_else(Task::none, |session| begin_close(state, session, false))
                }
            }
        }
        Message::SessionEvent(serial, transport::Event::Output(bytes)) => {
            if state
                .session
                .as_ref()
                .is_some_and(|session| session.serial == serial)
            {
                state.terminal.feed(&bytes);
                return drain_terminal_responses(state);
            }
            Task::none()
        }
        Message::SessionEvent(serial, transport::Event::InputEnded { error }) => {
            if state
                .session
                .as_ref()
                .is_some_and(|session| session.serial == serial)
            {
                state.input_ended = true;
                state.error = Some(error);
                state.status = Some("Command input stopped · Receiving remaining output…".into());
            }
            Task::none()
        }
        Message::SessionEvent(
            serial,
            transport::Event::TransportEnded {
                exit_code,
                io_error,
                cancelled,
            },
        ) => {
            if state
                .session
                .as_ref()
                .is_some_and(|session| session.serial == serial)
            {
                state.input_ended = true;
                state.mouse_input.clear();
                state.terminal.finish_output();
                state.terminal.set_focused(false);
                let _ = state.terminal.drain_responses();
                if let Some(error) = io_error {
                    state.error = Some(error);
                }
                state.status = Some(match exit_code {
                    Some(code) => format!("Shell exited with code {code} · Closing connection…"),
                    None if cancelled => "Disconnecting terminal…".into(),
                    None if is_command_stream(state) => {
                        "Command stream ended · Exit status unavailable · Closing connection…"
                            .into()
                    }
                    None => "Terminal ended · Closing connection…".into(),
                });
            }
            Task::none()
        }
        Message::SessionEvent(serial, transport::Event::Finished(_)) => {
            if state
                .session
                .as_ref()
                .is_some_and(|session| session.serial == serial)
            {
                let session = state.session.take().expect("matched session");
                begin_close(state, session, false)
            } else {
                Task::none()
            }
        }
        Message::SessionChannelClosed(serial) => {
            if state
                .session
                .as_ref()
                .is_some_and(|session| session.serial == serial)
            {
                let session = state.session.take().expect("matched session");
                state.error =
                    Some("The terminal worker stopped without a completion message".into());
                begin_close(state, session, false)
            } else {
                Task::none()
            }
        }
        Message::Closed(serial, completion) => {
            let Some(completion) = completion.take() else {
                return Task::none();
            };
            if let Some(session) = state.closing.remove(&serial) {
                if let Some(error) = completion.cleanup_error {
                    state.failed_cleanup.insert(serial, (session, error));
                } else {
                    state.session_origins.remove(&serial);
                }
                if serial == state.terminal_serial {
                    state.terminal.finish_output();
                    state.terminal.set_focused(false);
                    let _ = state.terminal.drain_responses();
                    state.mouse_input.clear();
                    if let Some(error) = completion.io_error {
                        state.error = Some(error);
                    }
                    state.input_ended = true;
                    state.status = Some(match completion.exit_code {
                        Some(code) => format!("Shell exited with code {code}"),
                        None if completion.cancelled => "Connection disconnected".into(),
                        None if is_command_stream(state) => {
                            "Command stream ended · Exit status unavailable".into()
                        }
                        None => "Terminal closed".into(),
                    });
                }
            }
            Task::none()
        }
        _ => Task::none(),
    };
    Task::batch([task, maybe_refresh(state)])
}

fn finish_pending(state: &mut State, serial: u64, context: &Context) -> bool {
    if state
        .pending
        .as_ref()
        .is_some_and(|pending| pending.serial == serial && &pending.context == context)
    {
        state.pending = None;
        true
    } else {
        false
    }
}

fn begin_close(state: &mut State, session: Arc<transport::Session>, retry: bool) -> Task<Message> {
    let serial = session.serial;
    if state.closing.contains_key(&serial) {
        return Task::none();
    }
    if serial == state.terminal_serial
        && !state.input_ended
        && let Err(error) = state.mouse_input.release(|bytes| session.send(bytes))
    {
        // A rejected enqueue keeps its release obligation until this exact
        // session has settled. Closing also permanently ends its remote input.
        state.error.get_or_insert(error);
    }
    state.closing.insert(serial, session.clone());
    Task::perform(
        async move {
            if retry {
                session.retry_cleanup().await
            } else {
                session.close().await
            }
        },
        move |completion| Message::Closed(serial, OwnedCompletion::new(completion)),
    )
}

fn maybe_refresh(state: &mut State) -> Task<Message> {
    if !state.needs_refresh
        || state.pending.is_some()
        || !state.closing.is_empty()
        || !state.failed_cleanup.is_empty()
    {
        return Task::none();
    }
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    state.needs_refresh = false;
    state.sequence = state.sequence.wrapping_add(1);
    let serial = state.sequence;
    state.pending = Some(Pending {
        serial,
        context: context.clone(),
    });
    let result_context = context.clone();
    Task::perform(
        async move { load_directory(&context).await },
        move |result| Message::Loaded(serial, result_context.clone(), result),
    )
}

fn engine(context: &Context) -> Result<SshEngine, String> {
    SshEngine::open_with_provider_endpoint(
        SshEngine::default_config_dir(),
        context.endpoint.clone(),
    )
    .map_err(|error| error.to_string())
}

async fn load_directory(context: &Context) -> Result<Directory, String> {
    let engine = engine(context)?;
    let owner = engine
        .current_owner()
        .await
        .map_err(|error| error.to_string())?;
    if owner.account_id != context.account_id {
        return Err("The account changed; reopen SSH to refresh its context".into());
    }
    let hosts = engine.discover().await.map_err(|error| error.to_string())?;
    if engine
        .current_owner()
        .await
        .map_err(|error| error.to_string())?
        != owner
    {
        return Err("The account or device changed while loading shells".into());
    }
    Ok(Directory { hosts })
}

async fn open_session(
    serial: u64,
    context: &Context,
    requested: &HostRecord,
    columns: usize,
    rows: usize,
) -> Result<Arc<transport::Session>, transport::OpenFailure> {
    let engine = engine(context)?;
    let owner = engine
        .current_owner()
        .await
        .map_err(|error| error.to_string())?;
    if owner.account_id != context.account_id {
        return Err("The account changed; refresh shells before connecting"
            .to_owned()
            .into());
    }
    let hosts = engine.discover().await.map_err(|error| error.to_string())?;
    let host = hosts
        .into_iter()
        .find(|host| HostKey::of(host) == HostKey::of(requested))
        .ok_or_else(|| "This shell is no longer available; refresh the directory".to_owned())?;
    if host.tunnel_id != requested.tunnel_id
        || host.terminal_protocol != requested.terminal_protocol
    {
        return Err(
            "This shell changed; review its current details before connecting"
                .to_owned()
                .into(),
        );
    }
    if engine
        .current_owner()
        .await
        .map_err(|error| error.to_string())?
        != owner
    {
        return Err("The account or device changed before connecting"
            .to_owned()
            .into());
    }
    transport::Session::open(serial, &engine, &host, columns, rows).await
}

fn is_command_stream(state: &State) -> bool {
    state
        .last_host
        .as_ref()
        .is_some_and(|host| host.terminal_protocol.is_none())
}

fn retain_current_command(state: &mut State) {
    let (Some(context), Some(host)) = (&state.context, &state.last_host) else {
        return;
    };
    if host.terminal_protocol.is_some() {
        return;
    }
    let key = HostKey::of(host);
    if command::is_empty(&state.command) {
        state.retained_commands.remove(&key);
    } else {
        state.retained_commands.insert(
            key,
            RetainedCommand {
                local_account: context.account_id.clone(),
                host: host.clone(),
                draft: std::mem::take(&mut state.command),
            },
        );
    }
}

fn restore_retained_command(state: &mut State, context: &Context, host: &HostRecord) {
    let key = HostKey::of(host);
    if host.terminal_protocol.is_none()
        && state
            .retained_commands
            .get(&key)
            .is_some_and(|draft| draft.local_account == context.account_id)
        && let Some(retained) = state.retained_commands.remove(&key)
    {
        // Restoration requires an accepted, exact-host connection. Merely
        // re-binding Provider never reconnects or resends any retained input.
        state.command = retained.draft;
    }
}

fn session_mode_label(mode: transport::SessionMode) -> &'static str {
    match mode {
        transport::SessionMode::Pty => "Terminal",
        transport::SessionMode::CommandStream => "Command stream",
    }
}

fn command_view_matches(state: &State, serial: u64, epoch: u64) -> bool {
    state.context.is_some()
        && state.visible
        && state.page == Page::Remote
        && serial == state.terminal_serial
        && epoch == state.view_epoch
        && is_command_stream(state)
}

fn command_input_matches(state: &State, serial: u64, epoch: u64, revision: u64) -> bool {
    command_view_matches(state, serial, epoch)
        && revision == command::revision(&state.command)
        && !state.input_ended
        && state.session.as_ref().is_some_and(|session| {
            session.serial == serial
                && session.mode() == transport::SessionMode::CommandStream
                && state.session_origins.get(&serial) == state.context.as_ref()
        })
}

fn send_command(state: &mut State, revision: u64, blank: bool) -> Task<Message> {
    let session = state
        .session
        .as_ref()
        .expect("matched command input owner")
        .clone();
    submit_command_draft(state, revision, blank, move |bytes| session.send(bytes))
}

fn submit_command_draft(
    state: &mut State,
    revision: u64,
    blank: bool,
    send: impl FnOnce(Vec<u8>) -> Result<(), String>,
) -> Task<Message> {
    let prepared = if blank {
        command::prepare_blank_line(&state.command, revision)
    } else {
        command::prepare_submit(&state.command, revision)
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            state.error = Some(error.to_string());
            return Task::none();
        }
    };
    if let Err(error) = send(prepared.bytes.clone()) {
        // Rejection never consumes the draft or retries a possibly delivered
        // input automatically. A later explicit attempt rechecks this owner.
        state.error = Some(format!(
            "Input could not be queued. Your draft has been kept. {error}"
        ));
        return Task::none();
    }
    command::accept_submission(&mut state.command, revision);
    // The most recent locally queued input has its own bounded display. Never
    // inject it between arbitrary remote UTF-8/VT byte chunks in the parser.
    state.last_submission = Some(local_command_display(&prepared.bytes));
    state.status = Some("Command stream · Input queued locally".into());
    state.error = None;
    drain_terminal_responses(state)
}

fn local_command_display(bytes: &[u8]) -> String {
    // Local echo is visibly attributed, never mistaken for a remote prompt or
    // acknowledgement. Escape control characters only in the display copy;
    // the transport already accepted the unchanged prepared bytes.
    let mut display = String::from("Queued locally; execution not confirmed:\n");
    for character in String::from_utf8_lossy(bytes).chars() {
        match character {
            '\n' => display.push('\n'),
            '\t' => display.push('\t'),
            character if character.is_control() => {
                display.extend(character.escape_default());
            }
            character => display.push(character),
        }
    }
    display
}

fn terminal_event(state: &mut State, event: terminal_widget::Event) -> Task<Message> {
    use terminal_widget::Event;
    match event {
        Event::Input(bytes) => {
            if state.visible
                && state.page == Page::Remote
                && !state.input_ended
                && let Some(session) = &state.session
                && session.mode() == transport::SessionMode::Pty
            {
                if let Err(error) = session.send(bytes) {
                    state.error = Some(error);
                    let session = state.session.take().expect("active input owner");
                    return begin_close(state, session, false);
                } else {
                    state.terminal.scroll_to_bottom();
                }
            }
        }
        Event::Mouse(event) => {
            if !state.input_ended
                && let Some(session) = state.session.clone()
                && session.mode() == transport::SessionMode::Pty
                && let Err(error) = state
                    .mouse_input
                    .dispatch(event, |bytes| session.send(bytes))
            {
                state.error = Some(error);
                state.session = None;
                return begin_close(state, session, false);
            }
        }
        Event::InputError(error) => state.error = Some(error),
        Event::Resize {
            columns,
            rows,
            cell_width,
            cell_height,
        } => {
            state.terminal.resize(columns, rows);
            state.terminal.set_cell_size(cell_width, cell_height);
            if !state.input_ended
                && let Some(session) = &state.session
                && session.mode() == transport::SessionMode::Pty
                && let Err(error) = session.resize(columns, rows)
            {
                state.error = Some(error);
            }
            return drain_terminal_responses(state);
        }
        Event::FocusChanged(focused) => {
            let focused = focused
                && state.visible
                && state.page == Page::Remote
                && state.session.is_some()
                && !is_command_stream(state)
                && !state.input_ended;
            state.terminal.set_focused(focused);
            return drain_terminal_responses(state);
        }
        Event::Scroll(lines) => state.terminal.scroll(lines),
        Event::ScrollToBottom => state.terminal.scroll_to_bottom(),
        Event::SelectStart { row, column, side } => {
            state.terminal.begin_selection(row, column, side)
        }
        Event::SelectUpdate { row, column, side } => {
            state.terminal.update_selection(row, column, side)
        }
        Event::ClearSelection => state.terminal.clear_selection(),
        Event::TraverseFocus { backward } => {
            let release = release_mouse_input(state);
            state.terminal.set_focused(false);
            let traversal = if backward {
                iced::widget::operation::focus_previous()
            } else {
                iced::widget::operation::focus_next()
            };
            return Task::batch([release, drain_terminal_responses(state), traversal]);
        }
    }
    Task::none()
}

fn release_mouse_input(state: &mut State) -> Task<Message> {
    if !state.input_ended
        && let Some(session) = state.session.clone()
        && session.mode() == transport::SessionMode::Pty
        && let Err(error) = state.mouse_input.release(|bytes| session.send(bytes))
    {
        state.error.get_or_insert(error);
        state.session = None;
        return begin_close(state, session, false);
    }
    Task::none()
}

fn drain_terminal_responses(state: &mut State) -> Task<Message> {
    let responses = state.terminal.drain_responses();
    // A command stream has no terminal-input channel. Queries, focus/mouse
    // reports and renderer-generated replies must never become shell commands.
    if state.input_ended || is_command_stream(state) {
        return Task::none();
    }
    let error = match responses {
        Ok(responses) => state.session.as_ref().and_then(|session| {
            responses
                .into_iter()
                .find_map(|response| session.send(response).err())
        }),
        Err(error) => Some(error.into()),
    };
    if let Some(error) = error {
        state.error = Some(error);
        // Dropping terminal replies would desynchronize the peer. Permanently
        // close this session and report the fault rather than continuing.
        return state
            .session
            .take()
            .map_or_else(Task::none, |session| begin_close(state, session, false));
    }
    Task::none()
}

fn selected_host(state: &State) -> Option<&HostRecord> {
    let selected = state.selected.as_ref()?;
    state
        .hosts
        .iter()
        .find(|host| HostKey::of(host) == *selected)
}

fn can_connect(state: &State) -> bool {
    state.context.is_some()
        && state.last_host.is_none()
        && state.pending.is_none()
        && state.session.is_none()
        && state.closing.is_empty()
        && state.failed_cleanup.is_empty()
        && selected_host(state).is_some_and(|host| {
            transport::SessionMode::from_protocol(host.terminal_protocol.as_deref()).is_ok()
        })
}

fn terminal_unavailable_reason(host: &HostRecord) -> Option<&'static str> {
    match host.terminal_protocol.as_deref() {
        Some(centeral_sdk::terminal_stream::PROTOCOL) => None,
        None => None,
        Some(_) => Some(
            "This shell advertises an unsupported terminal protocol. Update Centeral on both devices before opening it here.",
        ),
    }
}

fn scoped_id(state: &State, semantic: &str) -> String {
    match &state.context {
        Some(context) => format!(
            "ssh:{}:{}:{semantic}",
            context.account_id, context.generation
        ),
        None => format!("ssh:signed-out:{semantic}"),
    }
}

fn control<'a>(
    state: &State,
    id: &str,
    label: &'a str,
    action: Option<Message>,
) -> Element<'a, Message> {
    // Two command-stream toolbars share the minimum-height shell with the
    // 72px editor. Keep complete labels and 28px targets without shrinking it.
    let vertical_padding = if state.page == Page::Remote
        && (state.last_host.is_some() || state.session.is_some())
        && is_command_stream(state)
    {
        4
    } else {
        8
    };
    keyboard::keyboard_control(
        scoped_id(state, id),
        action.clone(),
        button(label)
            .on_press_maybe(action)
            .padding([vertical_padding, 12]),
    )
}

fn page_control<'a>(
    state: &State,
    owner: Option<&Accessibility>,
    id: &str,
    label: &'a str,
    page: Page,
) -> Element<'a, Message> {
    let selected = state.page == page;
    let action = (!selected).then_some(Message::Page(page));
    let content = keyboard::keyboard_control(
        scoped_id(state, id),
        action.clone(),
        button(label)
            .on_press_maybe(action.clone())
            .padding([8, 12])
            .style(if selected {
                super::super::selected_button_style
            } else {
                button::text
            }),
    );
    controls::annotated(
        state,
        owner,
        id,
        label.into(),
        action.as_ref(),
        (iced_winit::accessibility::ControlRole::Tab, Some(selected)),
        content,
    )
}

#[cfg(test)]
pub fn view(state: &State) -> Element<'_, Message> {
    view_accessible(state, None)
}

#[cfg(test)]
pub fn view_accessible<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
) -> Element<'a, Message> {
    view_with_controls(state, access, None)
}

pub fn view_with_controls<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    owner: Option<&Accessibility>,
) -> Element<'a, Message> {
    let tabs = row![
        page_control(
            state,
            owner,
            "ssh-remote-page",
            "Remote shells",
            Page::Remote
        ),
        page_control(
            state,
            owner,
            "ssh-local-page",
            "This device",
            Page::ThisDevice
        ),
    ]
    .spacing(8);
    let tabs = controls::group(
        state,
        "ssh-pages",
        iced_winit::accessibility::GroupRole::TabList,
        "Shell location".into(),
        tabs,
    );
    let mut notice = column![];
    let mut has_notice = true;
    if state.page != Page::ThisDevice && hosting::shutdown_error(&state.hosting).is_some() {
        notice = notice.push(management_control(
            state,
            owner,
            "ssh-local-cleanup-page",
            "Review local shell cleanup",
            Some(Message::Page(Page::ThisDevice)),
        ));
    } else if state.page != Page::Remote && remote_cleanup_error(state).is_some() {
        notice = notice.push(management_control(
            state,
            owner,
            "ssh-remote-cleanup-page",
            "Review remote terminal cleanup",
            Some(Message::Page(Page::Remote)),
        ));
    } else if let Some(name) = hosting::active_name(&state.hosting) {
        notice = notice.push(management_text(
            state,
            "hosting-status",
            iced_winit::accessibility::TextRole::Status,
            format!("Hosting: {name}"),
            true,
            12,
        ));
    } else {
        has_notice = false;
    }
    if state.page == Page::Remote
        && (state.last_host.is_some() || state.session.is_some())
        && is_command_stream(state)
    {
        return command_stream_view(state, tabs, notice.into(), has_notice, access, owner);
    }
    let mut body = column![container(tabs).padding(iced::Padding::default().bottom(10))]
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill);
    // This role never disappears: cleanup/hosting notices must not shift the
    // editor's widget ancestry and reset its selection or keyboard focus.
    body = body.push(
        container(notice).padding(iced::Padding::default().bottom(if has_notice { 10 } else { 0 })),
    );
    body.push(match state.page {
        Page::Remote => remote_view(state, access, owner),
        Page::ThisDevice => {
            hosting::view_with_controls(&state.hosting, owner).map(Message::Hosting)
        }
    })
    .into()
}

fn cleanup_retry<'a>(state: &'a State, owner: Option<&Accessibility>) -> Element<'a, Message> {
    management_control(
        state,
        owner,
        "ssh-retry-cleanup",
        "Retry cleanup",
        state
            .closing
            .is_empty()
            .then(|| Message::RetryCleanup(state.failed_cleanup.keys().copied().collect())),
    )
}

fn remote_notices<'a>(
    state: &'a State,
    owner: Option<&Accessibility>,
    inline_error_dismiss: bool,
    inline_cleanup_retry: bool,
) -> (Element<'a, Message>, bool) {
    let mut notices = column![].spacing(8).width(Length::Fill);
    let has_notices = remote_cleanup_error(state).is_some()
        || state.error.is_some()
        || command::error(&state.command).is_some()
        || !state.retained_commands.is_empty()
        || state.retired_cleanup_notice.is_some();
    for (key, retained) in &state.retained_commands {
        if state
            .context
            .as_ref()
            .is_some_and(|context| context.account_id == retained.local_account)
        {
            let selectable = state.last_host.is_none()
                && state.session.is_none()
                && state
                    .hosts
                    .iter()
                    .any(|host| HostKey::of(host) == *key && host.terminal_protocol.is_none());
            notices = notices.push(column![
                management_text(state,&format!("retained-{}",key.control_id()),iced_winit::accessibility::TextRole::Status,format!("Unsent input kept for {} on {}. Open that command stream to continue; nothing will be sent automatically.",retained.host.name,retained.host.device_name),true,13),
                management_control(state, owner, &format!("ssh-draft-select-{}", key.control_id()), "Select shell",
                    selectable.then(|| Message::Select(key.clone()))),
            ].spacing(4));
        }
    }
    if let Some(notice) = &state.retired_cleanup_notice {
        notices = notices.push(
            column![
                management_text(
                    state,
                    "retired-heading",
                    iced_winit::accessibility::TextRole::Heading,
                    "Previous connection cleanup".into(),
                    false,
                    18
                ),
                management_text(
                    state,
                    "retired-notice",
                    iced_winit::accessibility::TextRole::Status,
                    notice.clone(),
                    true,
                    14
                ),
            ]
            .spacing(6),
        );
    }
    if let Some(error) = remote_cleanup_error(state) {
        let mut cleanup = column![
            management_text(
                state,
                "cleanup-heading",
                iced_winit::accessibility::TextRole::Heading,
                "Terminal cleanup needs attention".into(),
                false,
                18
            ),
            management_text(
                state,
                "remote-feedback",
                iced_winit::accessibility::TextRole::Status,
                error.to_owned(),
                true,
                14
            ),
        ]
        .spacing(8)
        .width(Length::Fill);
        if inline_cleanup_retry {
            cleanup = cleanup.push(cleanup_retry(state, owner));
        }
        notices = notices.push(cleanup);
    }
    if let Some(error) = &state.error {
        let mut error_notice = column![management_text(
            state,
            "remote-feedback",
            iced_winit::accessibility::TextRole::Status,
            error.to_owned(),
            true,
            14
        )]
        .spacing(6);
        if inline_error_dismiss {
            error_notice = error_notice.push(management_control(
                state,
                owner,
                "ssh-dismiss-error",
                "Dismiss",
                Some(Message::DismissError),
            ));
        }
        notices = notices.push(error_notice);
    }
    if let Some(error) = command::error(&state.command) {
        notices = notices.push(management_text(
            state,
            "remote-feedback",
            iced_winit::accessibility::TextRole::Status,
            error.to_owned(),
            true,
            14,
        ));
    }
    (notices.into(), has_notices)
}

fn command_stream_view<'a>(
    state: &'a State,
    tabs: Element<'a, Message>,
    notice: Element<'a, Message>,
    has_notice: bool,
    access: Option<&ssh_access::Access>,
    owner: Option<&Accessibility>,
) -> Element<'a, Message> {
    let serial = state.terminal_serial;
    let epoch = state.view_epoch;
    let revision = command::revision(&state.command);
    let input_open = command_input_matches(state, serial, epoch, revision);
    let empty = command::is_empty(&state.command);
    let name = state
        .last_host
        .as_ref()
        .map_or("Command stream", |host| host.name.as_str());
    let (notices, has_notices) = remote_notices(state, owner, false, true);
    let latest = state.last_submission.as_deref();
    let header = row![
        tabs,
        scrollable(
            column![
                management_text(
                    state,
                    "session-heading",
                    iced_winit::accessibility::TextRole::Heading,
                    name.into(),
                    false,
                    16
                ),
                management_text(
                    state,
                    "session-status",
                    iced_winit::accessibility::TextRole::Status,
                    state.status.clone().unwrap_or("Command stream".into()),
                    true,
                    12
                ),
            ]
            .spacing(2)
        )
        .height(40)
        .width(Length::Fill),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    let feedback = row![
        scrollable(
            iced::widget::Column::from_vec(vec![notice, notices])
                .spacing(if has_notice { 4 } else { 0 })
                .width(Length::Fill)
        )
        .height(if has_notice || has_notices { 40 } else { 0 })
        .width(Length::Fill),
        scrollable(
            text(latest.unwrap_or(""))
                .size(12)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
        )
        .spacing(4)
        .height(if latest.is_some() { 40 } else { 0 })
        .width(Length::Fill),
    ]
    .spacing(8)
    .height(if has_notice || has_notices || latest.is_some() {
        40
    } else {
        0
    });
    let output = semantic_output(state, access, false);
    let editor = command::editor(
        &state.command,
        command_view_matches(state, serial, epoch),
        scoped_id(state, &format!("ssh-command-{serial}-{epoch}")),
    )
    .map(move |message| Message::CommandEdited(serial, epoch, message));
    let editor = semantic_editor(state, access, editor);
    let work = row![output, container(editor).width(Length::Fill)]
        .spacing(8)
        .height(Length::Fill)
        .width(Length::Fill);
    let mut actions = row![
        semantic_send(state, access, input_open && !empty),
        semantic_blank(state, access, input_open && empty),
        semantic_finish(
            state,
            access,
            input_open && command::can_finish_input(&state.command, revision)
        ),
        management_control(
            state,
            owner,
            "ssh-clear",
            "Clear",
            Some(Message::Clear(serial))
        ),
    ]
    .spacing(8);
    // Keep dismissal outside the compact notice viewport: its button and gap
    // otherwise let a wheel step scroll the error tail entirely out of view.
    if state.error.is_some() {
        actions = actions.push(management_control(
            state,
            owner,
            "ssh-dismiss-error",
            "Dismiss",
            Some(Message::DismissError),
        ));
    }
    // Give the hint the full width: squeezing it between three controls at the
    // minimum shell width steals height from the fixed 72px command editor.
    let focus_help = container(management_text(
        state,
        "terminal-focus-help",
        iced_winit::accessibility::TextRole::Paragraph,
        "Tab leaves the output · Ctrl+Tab also works".into(),
        false,
        12,
    ))
    .width(Length::Fill);
    let footer = row![
        announcement_control(state, access),
        Space::new().width(Length::Fill),
        management_control(
            state,
            owner,
            "ssh-disconnect",
            "Disconnect",
            state
                .session
                .is_some()
                .then_some(Message::Disconnect(serial))
        ),
        management_control(
            state,
            owner,
            "ssh-back",
            "Shells",
            (state.session.is_none() && state.pending.is_none())
                .then_some(Message::BackToShells(serial))
        ),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    // Fixed slots retain editor focus/selection while errors and submissions change.
    // Parallel output/input and feedback/history panes keep both usable at 520x480.
    iced::widget::Column::from_vec(vec![
        header.into(),
        feedback.into(),
        work.into(),
        management_text(
            state,
            "line-input-help",
            iced_winit::accessibility::TextRole::Paragraph,
            "Line input only · Enter adds a line; Send submits input.".into(),
            false,
            12,
        ),
        actions.into(),
        focus_help.into(),
        footer.into(),
    ])
    .spacing(2)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn remote_view<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    owner: Option<&Accessibility>,
) -> Element<'a, Message> {
    let mut body = column![]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill);
    let cleanup_needed = remote_cleanup_error(state).is_some();
    let (notices, has_notices) = remote_notices(state, owner, true, false);
    // Keep Retry outside the scrolling text and retain a complete output row at
    // the minimum size. Other notices keep their existing 80px bound.
    let notice_height = if cleanup_needed {
        56
    } else if has_notices {
        80
    } else {
        0
    };
    let mut feedback = row![
        container(
            scrollable(notices)
                .spacing(4)
                .height(Length::Shrink)
                .width(Length::Fill)
        )
        .max_height(notice_height)
        .width(Length::Fill)
    ]
    .spacing(8)
    .width(Length::Fill)
    .align_y(iced::Alignment::Center);
    if cleanup_needed {
        feedback = feedback.push(cleanup_retry(state, owner));
    }
    // The fixed feedback slot retains the terminal subtree when notices change.
    body = body.push(feedback);
    if state.last_host.is_some() || state.session.is_some() {
        let name = state
            .last_host
            .as_ref()
            .map(|host| host.name.as_str())
            .unwrap_or("Terminal");
        let toolbar = row![
            column![
                management_text(
                    state,
                    "session-heading",
                    iced_winit::accessibility::TextRole::Heading,
                    name.into(),
                    false,
                    18
                ),
                session_status_view(state)
            ]
            .spacing(4)
            .width(Length::Fill),
            management_control(
                state,
                owner,
                "ssh-clear",
                "Clear",
                Some(Message::Clear(state.terminal_serial))
            ),
            management_control(
                state,
                owner,
                "ssh-disconnect",
                "Disconnect",
                state
                    .session
                    .is_some()
                    .then_some(Message::Disconnect(state.terminal_serial))
            ),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);
        body = body.push(toolbar);
        body = body.push(semantic_output(
            state,
            access,
            state.visible
                && state.page == Page::Remote
                && state.session.is_some()
                && !is_command_stream(state)
                && !state.input_ended,
        ));
        if is_command_stream(state) {
            body = body.push(command_editor_view(state, access));
        }
        body = body.push(
            row![
                announcement_control(state, access),
                container(management_text(
                    state,
                    "terminal-focus-help",
                    iced_winit::accessibility::TextRole::Paragraph,
                    if is_command_stream(state) {
                        "Tab leaves the output · Ctrl+Tab also works"
                    } else {
                        "Ctrl+Tab leaves the terminal"
                    }
                    .into(),
                    false,
                    12
                ))
                .width(Length::Fill),
                management_control(
                    state,
                    owner,
                    "ssh-back",
                    "Shells",
                    (state.session.is_none() && state.pending.is_none())
                        .then_some(Message::BackToShells(state.terminal_serial))
                ),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    } else {
        body = body.push(
            row![
                container(management_text(
                    state,
                    "shells-heading",
                    iced_winit::accessibility::TextRole::Heading,
                    "Available shells".into(),
                    false,
                    18
                ))
                .width(Length::Fill),
                management_control(
                    state,
                    owner,
                    "ssh-refresh",
                    "Refresh",
                    (state.context.is_some() && state.pending.is_none())
                        .then_some(Message::Refresh)
                ),
            ]
            .spacing(8),
        );
        if state.context.is_none() {
            body = body.push(management_text(
                state,
                "shells-empty",
                iced_winit::accessibility::TextRole::Status,
                "Sign in to use your shells.".into(),
                false,
                14,
            ));
        } else if state.pending.is_some() {
            body = body.push(management_text(
                state,
                "shells-loading",
                iced_winit::accessibility::TextRole::Status,
                state.status.clone().unwrap_or("Loading shells...".into()),
                false,
                14,
            ));
        } else if state.hosts.is_empty() {
            body = body.push(management_text(state,"shells-empty",iced_winit::accessibility::TextRole::Status,"No shells are available. Start a shell on one of your connected devices, then refresh.".into(),false,14));
        }
        let mut hosts = column![].spacing(8).width(Length::Fill);
        for host in &state.hosts {
            let key = HostKey::of(host);
            let action = Some(Message::Select(key.clone()));
            let label =
                column![text(&host.name).size(16), text(&host.device_name).size(12),].spacing(3);
            let selected = state.selected.as_ref() == Some(&key);
            let candidate = button(label)
                .width(Length::Fill)
                .padding(12)
                .on_press_maybe(action.clone())
                .style(if selected {
                    button::primary
                } else {
                    button::secondary
                });
            let content = keyboard::keyboard_control(
                scoped_id(state, &key.control_id()),
                action.clone(),
                candidate,
            );
            hosts = hosts.push(controls::annotated(
                state,
                owner,
                &key.control_id(),
                format!("{} — {}", host.name, host.device_name),
                action.as_ref(),
                (
                    iced_winit::accessibility::ControlRole::ListItem,
                    Some(selected),
                ),
                content,
            ));
        }
        let selected = selected_host(state);
        let mut directory = column![controls::group(
            state,
            "host-list",
            iced_winit::accessibility::GroupRole::List,
            "Available shells".into(),
            hosts
        )]
        .spacing(8)
        .width(Length::Fill);
        if let Some(host) = selected {
            if host.terminal_protocol.is_none() {
                directory = directory.push(management_text(state,"command-limit",iced_winit::accessibility::TextRole::Paragraph,"Command stream · Send lines of input. Full-screen apps, job control and terminal resize are unavailable.".into(),false,14));
            }
            if let Some(reason) = terminal_unavailable_reason(host) {
                directory = directory.push(management_text(
                    state,
                    "protocol-unavailable",
                    iced_winit::accessibility::TextRole::Paragraph,
                    reason.into(),
                    false,
                    14,
                ));
            }
            directory = directory.push(
                column![
                    management_text(
                        state,
                        "host-account",
                        iced_winit::accessibility::TextRole::Paragraph,
                        format!("Account  {}", host.account_id),
                        false,
                        12
                    ),
                    management_text(
                        state,
                        "host-device",
                        iced_winit::accessibility::TextRole::Paragraph,
                        format!("Device  {}", host.device_id),
                        false,
                        12
                    ),
                ]
                .spacing(6),
            );
        }
        // Host choices and potentially long selected details share one viewport.
        // Details must not shrink the selected host's name below a readable row.
        body = body.push(
            scrollable(directory)
                .id(scoped_id(state, "ssh-directory"))
                .height(Length::Fill),
        );
        if let Some(host) = selected {
            body = body.push(management_control(
                state,
                owner,
                "ssh-connect",
                if host.terminal_protocol.is_none() {
                    "Open command stream"
                } else {
                    "Open terminal"
                },
                can_connect(state).then(|| {
                    Message::Connect(ConnectIntent {
                        context: state.context.clone().expect("connect requires context"),
                        host: host.clone(),
                    })
                }),
            ));
        } else {
            body = body.push(Space::new().height(4));
        }
    }
    container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn session_status_view(state: &State) -> Element<'_, Message> {
    let latest = if is_command_stream(state) {
        state.last_submission.as_deref()
    } else {
        None
    };
    column![
        management_text(
            state,
            "session-status",
            iced_winit::accessibility::TextRole::Status,
            state.status.clone().unwrap_or("Terminal".into()),
            true,
            12
        ),
        container(
            scrollable(
                text(latest.unwrap_or(""))
                    .size(12)
                    .wrapping(text::Wrapping::WordOrGlyph)
            )
            .height(Length::Fixed(if latest.is_some() { 40.0 } else { 0.0 }))
        )
        .padding(iced::Padding::default().top(if latest.is_some() { 4 } else { 0 })),
    ]
    .spacing(0)
    .width(Length::Fill)
    .into()
}

fn command_editor_view<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
) -> Element<'a, Message> {
    let serial = state.terminal_serial;
    let epoch = state.view_epoch;
    let revision = command::revision(&state.command);
    let input_open = command_input_matches(state, serial, epoch, revision);
    let empty = command::is_empty(&state.command);
    column![
        management_text(
            state,
            "line-input-help",
            iced_winit::accessibility::TextRole::Paragraph,
            "Line input only · Enter adds a line; Send submits input.".into(),
            false,
            12
        ),
        semantic_editor(
            state,
            access,
            command::editor(
                &state.command,
                command_view_matches(state, serial, epoch),
                scoped_id(state, &format!("ssh-command-{serial}-{epoch}")),
            )
            .map(move |message| Message::CommandEdited(serial, epoch, message))
        ),
        row![
            semantic_send(state, access, input_open && !empty),
            semantic_blank(state, access, input_open && empty),
            semantic_finish(
                state,
                access,
                input_open && command::can_finish_input(&state.command, revision)
            ),
        ]
        .spacing(8),
    ]
    .spacing(6)
    .width(Length::Fill)
    .into()
}

#[derive(Clone)]
struct SessionSubscription {
    serial: u64,
    session: Arc<transport::Session>,
}

impl Hash for SessionSubscription {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        self.serial.hash(hasher);
    }
}

pub fn subscription(state: &State) -> Subscription<Message> {
    let session = state
        .session
        .as_ref()
        .map_or_else(Subscription::none, |session| {
            Subscription::run_with(
                SessionSubscription {
                    serial: session.serial,
                    session: session.clone(),
                },
                session_stream,
            )
        });
    let tick = if state.terminal.sync_deadline().is_some() {
        iced::time::every(std::time::Duration::from_millis(50)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    };
    Subscription::batch([
        session,
        tick,
        hosting::subscription(&state.hosting).map(Message::Hosting),
    ])
}

fn session_stream(data: &SessionSubscription) -> futures::stream::BoxStream<'static, Message> {
    let session = data.session.clone();
    let serial = data.serial;
    iced::stream::channel(32, async move |mut output| {
        loop {
            let Some(event) = session.next_event().await else {
                let _ = output.send(Message::SessionChannelClosed(serial)).await;
                break;
            };
            let finished = matches!(event, transport::Event::Finished(_));
            if output
                .send(Message::SessionEvent(serial, event))
                .await
                .is_err()
                || finished
            {
                break;
            }
        }
    })
    .boxed()
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub enum RenderFixture {
    Empty,
    Loading,
    Error,
    LegacySelected,
    LegacyOutput,
    LegacyOutputError,
    PtyOutput,
}

/// Pure real-view state for rendered review. No session, socket, host, Task or
/// configuration is created. Output scenes are explicitly disconnected.
#[cfg(test)]
pub fn render_fixture(kind: RenderFixture) -> State {
    let context = Context {
        account_id: "render-fixture-account".into(),
        generation: 1,
        endpoint: centeral_sdk::Endpoint {
            port: 0,
            token: "unused-render-fixture".into(),
        },
        config_dir: std::path::PathBuf::from("unused-render-fixture"),
    };
    let mut state = State {
        context: Some(context.clone()),
        ..State::default()
    };
    let legacy = matches!(
        kind,
        RenderFixture::LegacySelected
            | RenderFixture::LegacyOutput
            | RenderFixture::LegacyOutputError
    );
    let host = HostRecord {
        service_id: "render-fixture-shell".into(),
        name: "Development shell".into(),
        account_id: context.account_id.clone(),
        device_id: "render-fixture-device".into(),
        device_name: "Development computer".into(),
        tunnel_id: "render-fixture-tunnel".into(),
        active: true,
        updated_at: 0,
        group_ids: vec![],
        terminal_protocol: (!legacy).then(|| centeral_sdk::terminal_stream::PROTOCOL.into()),
    };
    match kind {
        RenderFixture::Empty => {}
        RenderFixture::Loading => {
            // This pending marker is synthetic presentation state, not a job.
            state.pending = Some(Pending { serial: 1, context });
            state.status = Some("Loading shells…".into());
        }
        RenderFixture::Error => {
            state.error = Some(
                "Could not load shells. Check the connection and choose Refresh to try again."
                    .into(),
            )
        }
        RenderFixture::LegacySelected => {
            state.selected = Some(HostKey::of(&host));
            state.hosts = vec![host];
        }
        RenderFixture::LegacyOutput
        | RenderFixture::LegacyOutputError
        | RenderFixture::PtyOutput => {
            state.last_host = Some(host);
            state.terminal_serial = 1;
            state.input_ended = true;
            if legacy {
                state.terminal.reset_command_stream();
                state
                    .terminal
                    .feed(b"Example command output\nOne input line at a time.\n");
                state.status = Some("Command stream disconnected · Example output".into());
                if matches!(kind, RenderFixture::LegacyOutputError) {
                    state.last_submission =
                        Some(local_command_display(b"printf 'example input'\n"));
                    state.error = Some("The connection stopped accepting input. Your unsent input has been kept. This is a deliberately long rendered-review error; output and local editing must remain usable, and controls must stay reachable at the minimum window size.".into());
                }
            } else {
                state
                    .terminal
                    .feed(b"Example terminal output\r\nReady for rendered review.\r\n");
                state.status = Some("Terminal disconnected · Example output".into());
            }
        }
    }
    state
}

#[cfg(test)]
pub fn render_fixture_hosting(status: &str) -> State {
    let mut state = render_fixture(RenderFixture::Empty);
    state.hosting =
        hosting::render_fixture(state.context.clone().expect("fixture context"), status);
    state.page = Page::ThisDevice;
    state
}

#[cfg(test)]
pub fn render_fixture_failed_creation(state: &mut State, error: &str) {
    hosting::render_fixture_failed_creation(&mut state.hosting, error);
}

#[cfg(test)]
pub fn render_fixture_is_host_stop(message: &Message) -> bool {
    matches!(message, Message::Hosting(hosting::Message::Stop(1)))
}

#[cfg(test)]
pub fn render_fixture_set_cleanup_error(state: &mut State, error: &str) {
    state.cleanup_fixture = test_support::cleanup_widget_fixture(error).cleanup_fixture;
}

#[cfg(test)]
pub fn render_fixture_terminal_text(state: &State) -> String {
    state.terminal.plain_text()
}

#[cfg(test)]
pub fn render_fixture_input_error(state: &State, error: &str) -> Message {
    Message::Terminal(
        state.terminal_serial,
        state.view_epoch,
        terminal_widget::Event::InputError(error.into()),
    )
}

#[cfg(test)]
pub fn render_fixture_command_text(state: &State) -> String {
    command::draft_text(&state.command)
}

#[cfg(test)]
pub fn render_fixture_command_id(state: &State) -> String {
    scoped_id(
        state,
        &format!("ssh-command-{}-{}", state.terminal_serial, state.view_epoch),
    )
}

#[cfg(test)]
pub fn render_fixture_is_forward_traversal(message: &Message) -> bool {
    matches!(
        message,
        Message::Terminal(
            _,
            _,
            terminal_widget::Event::TraverseFocus { backward: false }
        )
    )
}

#[cfg(test)]
pub fn render_fixture_is_metadata(message: &Message) -> bool {
    matches!(
        message,
        Message::Terminal(
            _,
            _,
            terminal_widget::Event::Resize { .. } | terminal_widget::Event::FocusChanged(_)
        )
    )
}

// Appended inside the private SSH module by compose_feature.py.
fn semantic_output<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    writable: bool,
) -> Element<'a, Message> {
    let serial = state.terminal_serial;
    let epoch = state.view_epoch;
    let id = format!("{}-{serial}-{epoch}", scoped_id(state, "terminal"));
    let output = terminal_widget::view(id.clone(), &state.terminal, writable)
        .map(move |event| Message::Terminal(serial, epoch, event));
    let Some(access) = access else {
        return output;
    };
    semantic_widget::wrap(
        output,
        id,
        ssh_access::scope(state),
        access.clone(),
        state.context.is_some() && state.visible && state.page == Page::Remote,
        semantic_widget::Kind::Output {
            terminal: &state.terminal,
            announcements: !state.announcements_paused,
        },
    )
}
fn semantic_editor<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    editor: Element<'a, Message>,
) -> Element<'a, Message> {
    let Some(access) = access else {
        return editor;
    };
    semantic_widget::wrap(
        editor,
        scoped_id(
            state,
            &format!("ssh-command-{}-{}", state.terminal_serial, state.view_epoch),
        ),
        ssh_access::scope(state),
        access.clone(),
        command_view_matches(state, state.terminal_serial, state.view_epoch),
        semantic_widget::Kind::Editor {
            state: &state.command,
        },
    )
}
fn semantic_send<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    enabled: bool,
) -> Element<'a, Message> {
    let revision = command::revision(&state.command);
    let content = control(
        state,
        "ssh-command-send",
        "Send",
        enabled.then_some(Message::SendCommand(
            state.terminal_serial,
            state.view_epoch,
            revision,
        )),
    );
    let Some(access) = access else {
        return content;
    };
    semantic_widget::wrap(
        content,
        scoped_id(state, "ssh-command-send"),
        ssh_access::scope(state),
        access.clone(),
        enabled,
        semantic_widget::Kind::Command {
            action: semantic_widget::CommandControl::Send,
            revision,
        },
    )
}
fn announcement_control<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
) -> Element<'a, Message> {
    let enabled = state.context.is_some()
        && state.visible
        && state.page == Page::Remote
        && state.announcement_revision != u64::MAX;
    let content = control(
        state,
        "ssh-output-announcements",
        if state.announcements_paused {
            "Announcements off"
        } else {
            "Announcements on"
        },
        enabled.then_some(Message::SetAnnouncements(
            ssh_access::scope(state),
            !state.announcements_paused,
        )),
    );
    let Some(access) = access else {
        return content;
    };
    semantic_widget::wrap(
        content,
        scoped_id(state, "ssh-output-announcements"),
        ssh_access::scope(state),
        access.clone(),
        enabled,
        semantic_widget::Kind::Announcements {
            paused: state.announcements_paused,
        },
    )
}

fn semantic_blank<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    enabled: bool,
) -> Element<'a, Message> {
    let revision = command::revision(&state.command);
    let content = control(
        state,
        "ssh-command-blank",
        "Blank line",
        enabled.then_some(Message::SendBlankLine(
            state.terminal_serial,
            state.view_epoch,
            revision,
        )),
    );
    let Some(access) = access else {
        return content;
    };
    semantic_widget::wrap(
        content,
        scoped_id(state, "ssh-command-blank"),
        ssh_access::scope(state),
        access.clone(),
        enabled,
        semantic_widget::Kind::Command {
            action: semantic_widget::CommandControl::Blank,
            revision,
        },
    )
}
fn semantic_finish<'a>(
    state: &'a State,
    access: Option<&ssh_access::Access>,
    enabled: bool,
) -> Element<'a, Message> {
    let revision = command::revision(&state.command);
    let content = control(
        state,
        "ssh-command-finish",
        "Finish input",
        enabled.then_some(Message::FinishInput(
            state.terminal_serial,
            state.view_epoch,
            revision,
        )),
    );
    let Some(access) = access else {
        return content;
    };
    semantic_widget::wrap(
        content,
        scoped_id(state, "ssh-command-finish"),
        ssh_access::scope(state),
        access.clone(),
        enabled,
        semantic_widget::Kind::Command {
            action: semantic_widget::CommandControl::Finish,
            revision,
        },
    )
}

fn management_control<'a>(
    state: &State,
    owner: Option<&Accessibility>,
    id: &str,
    label: &'a str,
    action: Option<Message>,
) -> Element<'a, Message> {
    let content = control(state, id, label, action.clone());
    controls::annotated(
        state,
        owner,
        id,
        label.into(),
        action.as_ref(),
        (iced_winit::accessibility::ControlRole::Button, None),
        content,
    )
}
fn management_text<'a>(
    state: &State,
    id: &str,
    role: iced_winit::accessibility::TextRole,
    value: String,
    announce: bool,
    size: u32,
) -> Element<'a, Message> {
    let content = text(value.clone())
        .size(size as f32)
        .wrapping(text::Wrapping::WordOrGlyph);
    controls::readable(state, id, role, value, announce, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(generation: u64) -> Context {
        Context {
            account_id: "test-account".into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 0,
                token: "owned-test-token".into(),
            },
            config_dir: std::path::PathBuf::from("unused-controller-test"),
        }
    }

    fn host(id: &str) -> HostRecord {
        HostRecord {
            service_id: id.into(),
            name: "Owned test shell".into(),
            account_id: "test-account".into(),
            device_id: "test-device".into(),
            device_name: "Owned test device".into(),
            tunnel_id: format!("test-tunnel-{id}"),
            active: true,
            updated_at: 1,
            group_ids: Vec::new(),
            terminal_protocol: Some(centeral_sdk::terminal_stream::PROTOCOL.into()),
        }
    }

    fn available(context: Context, selected: HostRecord) -> State {
        State {
            context: Some(context),
            selected: Some(HostKey::of(&selected)),
            hosts: vec![selected],
            ..State::default()
        }
    }

    #[test]
    fn same_account_restart_rejects_queued_connect_before_creating_work() {
        let host = host("one");
        let mut state = available(context(2), host.clone());
        let _ = update(
            &mut state,
            Message::Connect(ConnectIntent {
                context: context(1),
                host,
            }),
        );
        assert!(state.pending.is_none());
        assert!(state.session.is_none());
        assert_eq!(state.sequence, 0);
    }

    #[test]
    fn old_connect_button_never_retargets_to_new_selected_shell() {
        let old = host("one");
        let current = host("two");
        let mut state = available(context(1), current.clone());
        state.hosts.push(old.clone());
        let _ = update(
            &mut state,
            Message::Connect(ConnectIntent {
                context: context(1),
                host: old,
            }),
        );
        assert_eq!(state.selected, Some(HostKey::of(&current)));
        assert!(state.pending.is_none());
        assert_eq!(state.sequence, 0);
    }

    #[test]
    fn queued_connect_does_not_use_replaced_endpoint_even_in_same_generation() {
        let host = host("one");
        let old = context(1);
        let mut replacement = old.clone();
        replacement.endpoint.token = "different-owned-test-token".into();
        let mut state = available(replacement, host.clone());
        let _ = update(
            &mut state,
            Message::Connect(ConnectIntent { context: old, host }),
        );
        assert!(state.pending.is_none());
        assert_eq!(state.sequence, 0);
    }

    #[test]
    fn hidden_terminal_widget_messages_do_not_affect_foreground_page() {
        let mut state = State {
            terminal_serial: 9,
            ..State::default()
        };
        let _ = set_visible(&mut state, false);
        let _ = update(
            &mut state,
            Message::Terminal(
                9,
                0,
                terminal_widget::Event::InputError("hidden paste".into()),
            ),
        );
        assert!(state.error.is_none());
        let _ = set_visible(&mut state, true);
        let _ = update(
            &mut state,
            Message::Terminal(
                9,
                1,
                terminal_widget::Event::InputError("visible paste".into()),
            ),
        );
        assert_eq!(state.error.as_deref(), Some("visible paste"));
    }

    #[test]
    fn local_host_page_does_not_accept_remote_widget_messages() {
        let mut state = State {
            terminal_serial: 9,
            ..State::default()
        };
        let _ = update(&mut state, Message::Page(Page::ThisDevice));
        let _ = update(
            &mut state,
            Message::Terminal(
                9,
                0,
                terminal_widget::Event::InputError("hidden paste".into()),
            ),
        );
        assert!(state.error.is_none());
        assert_eq!(state.page, Page::ThisDevice);
    }

    #[test]
    fn previous_session_controls_cannot_clear_new_terminal_or_navigation() {
        let current = host("two");
        let mut state = State {
            terminal_serial: 10,
            last_host: Some(current.clone()),
            ..State::default()
        };
        state.terminal.feed(b"current transcript");
        let before = state.terminal.plain_text();
        let _ = update(&mut state, Message::Clear(9));
        let _ = update(&mut state, Message::BackToShells(9));
        assert_eq!(state.terminal.plain_text(), before);
        assert_eq!(state.last_host, Some(current));
    }

    #[test]
    fn legacy_protocol_is_admitted_and_unknown_protocol_stays_inspectable() {
        let mut selected = host("one");
        selected.terminal_protocol = None;
        let mut state = available(context(1), selected.clone());
        assert!(can_connect(&state));
        assert!(terminal_unavailable_reason(selected_host(&state).unwrap()).is_none());
        let task = update(
            &mut state,
            Message::Connect(ConnectIntent {
                context: context(1),
                host: selected.clone(),
            }),
        );
        assert!(state.pending.is_some());
        // Admission is real controller behavior, but the unpolled Task performs
        // no discovery, connection or external mutation in this test.
        drop(task);
        state.pending = None;
        selected.terminal_protocol = Some("future.protocol".into());
        state.hosts = vec![selected];
        assert!(!can_connect(&state));
        assert!(terminal_unavailable_reason(selected_host(&state).unwrap()).is_some());
    }

    #[test]
    fn cloned_async_completion_can_transfer_ownership_only_once() {
        let value = Arc::new(());
        let completion = OwnedCompletion::new(value.clone());
        let duplicate = completion.clone();
        let claimed = completion.take().expect("first delivery owns the value");
        assert!(Arc::ptr_eq(&value, &claimed));
        assert!(duplicate.take().is_none());
        assert!(completion.take().is_none());
    }

    #[test]
    fn pre_hide_widget_events_cannot_revive_after_same_session_view_returns() {
        let mut state = State {
            terminal_serial: 9,
            ..State::default()
        };
        let stale = Message::Terminal(
            9,
            state.view_epoch,
            terminal_widget::Event::InputError("old view input".into()),
        );
        let _ = set_visible(&mut state, false);
        let _ = set_visible(&mut state, true);
        let _ = update(&mut state, stale);
        assert!(state.error.is_none());
        let current = Message::Terminal(
            9,
            state.view_epoch,
            terminal_widget::Event::InputError("current view input".into()),
        );
        let _ = update(&mut state, current);
        assert_eq!(state.error.as_deref(), Some("current view input"));
    }

    #[test]
    fn subpage_round_trip_rejects_previous_terminal_view_events() {
        let mut state = State {
            terminal_serial: 9,
            ..State::default()
        };
        let stale = Message::Terminal(
            9,
            state.view_epoch,
            terminal_widget::Event::InputError("old terminal input".into()),
        );
        let _ = update(&mut state, Message::Page(Page::ThisDevice));
        let _ = update(&mut state, Message::Page(Page::Remote));
        let _ = update(&mut state, stale);
        assert!(state.error.is_none());
    }

    fn edit_command(state: &mut State, value: &str) {
        command::update(
            &mut state.command,
            command::Message::Edit(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Paste(Arc::new(value.into())),
            )),
        )
        .unwrap();
    }

    #[test]
    fn rejected_command_queue_keeps_draft_revision_and_transcript() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        edit_command(&mut state, "printf 'kept'\r\n");
        let revision = command::revision(&state.command);
        let transcript = state.terminal.plain_text();
        let mut attempted = Vec::new();
        let _ = submit_command_draft(&mut state, revision, false, |bytes| {
            attempted = bytes;
            Err("owned queue is full".into())
        });
        assert_eq!(attempted, b"printf 'kept'\n");
        assert_eq!(command::revision(&state.command), revision);
        assert_eq!(
            command::prepare_submit(&state.command, revision)
                .unwrap()
                .bytes,
            attempted
        );
        assert_eq!(state.terminal.plain_text(), transcript);
        assert!(
            state
                .error
                .as_deref()
                .unwrap()
                .contains("draft has been kept")
        );
    }

    #[test]
    fn admitted_command_is_locally_attributed_once_and_duplicate_send_is_not_replayed() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        edit_command(&mut state, "printf 'héllo'");
        let revision = command::revision(&state.command);
        let mut sent = Vec::new();
        let _ = submit_command_draft(&mut state, revision, false, |bytes| {
            sent.push(bytes);
            Ok(())
        });
        assert_eq!(sent, ["printf 'héllo'\n".as_bytes()]);
        assert!(command::is_empty(&state.command));
        assert_ne!(command::revision(&state.command), revision);
        let transcript = state.terminal.plain_text();
        let local_display = state.last_submission.clone();
        assert!(
            local_display
                .as_deref()
                .unwrap()
                .contains("Queued locally; execution not confirmed")
        );
        assert!(local_display.as_deref().unwrap().contains("printf 'héllo'"));
        let _ = submit_command_draft(&mut state, revision, false, |_| {
            panic!("duplicate captured Send must not enter the transport")
        });
        assert_eq!(state.terminal.plain_text(), transcript);
        assert_eq!(state.last_submission, local_display);
    }

    #[test]
    fn local_echo_escapes_controls_without_rewriting_accepted_command_bytes() {
        let bytes = "écho\tvalue\n\u{1b}[2J\0".as_bytes().to_vec();
        let before = bytes.clone();
        let display = local_command_display(&bytes);
        assert_eq!(bytes, before);
        assert!(!display.contains('\u{1b}'));
        assert!(!display.contains('\0'));
        assert!(display.contains("écho\tvalue\n"));
        assert!(display.contains("execution not confirmed"));
    }

    #[test]
    fn hidden_or_replaced_command_editor_events_cannot_edit_the_current_draft() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        let serial = state.terminal_serial;
        let epoch = state.view_epoch;
        let stale = Message::CommandEdited(
            serial,
            epoch,
            command::Message::Edit(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Paste(Arc::new("old view input".into())),
            )),
        );
        let _ = set_visible(&mut state, false);
        let _ = set_visible(&mut state, true);
        let _ = update(&mut state, stale);
        assert!(command::is_empty(&state.command));
        let revision = command::revision(&state.command);
        let _ = update(&mut state, Message::SendBlankLine(serial, epoch, revision));
        assert_eq!(command::revision(&state.command), revision);
        assert!(!command_view_matches(
            &state,
            serial.wrapping_add(1),
            state.view_epoch
        ));
    }

    #[test]
    fn disconnected_legacy_editor_keeps_local_draft_but_has_no_remote_admission() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        edit_command(&mut state, "keep this local");
        let serial = state.terminal_serial;
        let epoch = state.view_epoch;
        let revision = command::revision(&state.command);
        assert!(command_view_matches(&state, serial, epoch));
        assert!(!command_input_matches(&state, serial, epoch, revision));
        let _ = update(&mut state, Message::SendCommand(serial, epoch, revision));
        let _ = update(&mut state, Message::FinishInput(serial, epoch, revision));
        assert_eq!(
            command::prepare_submit(&state.command, revision)
                .unwrap()
                .bytes,
            b"keep this local\n"
        );
        let _ = set_context(&mut state, None);
        assert!(command::is_empty(&state.command));
    }

    #[test]
    fn local_submission_does_not_interleave_with_remote_utf8_csi_or_osc() {
        let streams: &[(&[u8], &[u8], &str)] = &[
            (&[0xe2], &[0x82, 0xac], "€"),
            (b"\x1b[3", b"1mred", "red"),
            (b"\x1b]0;part", b"ial title\x07tail", "tail"),
        ];
        for (first, second, expected) in streams {
            let mut state = render_fixture(RenderFixture::LegacyOutput);
            state.terminal.reset_command_stream();
            state.terminal.feed(first);
            edit_command(&mut state, "local command");
            let revision = command::revision(&state.command);
            let _ = submit_command_draft(&mut state, revision, false, |_| Ok(()));
            state.terminal.feed(second);
            assert_eq!(state.terminal.plain_text(), *expected);
            assert!(
                state
                    .last_submission
                    .as_deref()
                    .unwrap()
                    .contains("local command")
            );
        }
    }

    #[test]
    fn restart_retains_draft_until_exact_host_reconnect_without_automatic_submission() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        let original_host = state.last_host.clone().unwrap();
        let mut successor = state.context.clone().unwrap();
        successor.generation += 1;
        edit_command(&mut state, "unsent input");
        let original_revision = command::revision(&state.command);
        drop(suspend_context(&mut state));
        assert!(command::is_empty(&state.command));
        assert_eq!(state.retained_commands.len(), 1);
        drop(set_context(&mut state, Some(successor.clone())));
        assert!(command::is_empty(&state.command));
        assert!(state.session.is_none());
        let mut other_host = original_host.clone();
        other_host.service_id = "different-service".into();
        restore_retained_command(&mut state, &successor, &other_host);
        assert!(command::is_empty(&state.command));
        assert_eq!(state.retained_commands.len(), 1);
        restore_retained_command(&mut state, &successor, &original_host);
        assert_eq!(command::revision(&state.command), original_revision);
        assert_eq!(command::draft_text(&state.command), "unsent input");
        assert!(state.retained_commands.is_empty());
        assert!(
            state.session.is_none(),
            "state restoration is not connection or execution proof"
        );
    }

    #[test]
    fn explicit_logout_or_account_switch_discards_already_suspended_command() {
        for switch_account in [false, true] {
            let mut state = render_fixture(RenderFixture::LegacyOutput);
            edit_command(&mut state, "private unsent input");
            let mut other = state.context.clone().unwrap();
            other.account_id = "different-account".into();
            drop(suspend_context(&mut state));
            assert_eq!(state.retained_commands.len(), 1);
            drop(set_context(&mut state, switch_account.then_some(other)));
            assert!(state.retained_commands.is_empty());
            assert!(command::is_empty(&state.command));
        }
    }

    #[test]
    fn accepted_input_is_never_restored_as_an_unsent_restart_draft() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        edit_command(&mut state, "submitted once");
        let revision = command::revision(&state.command);
        let _ = submit_command_draft(&mut state, revision, false, |_| Ok(()));
        assert!(command::is_empty(&state.command));
        drop(suspend_context(&mut state));
        assert!(state.retained_commands.is_empty());
    }

    #[test]
    fn failed_same_host_reconnect_keeps_the_retained_unsent_draft() {
        let mut state = render_fixture(RenderFixture::LegacyOutput);
        let host = state.last_host.clone().unwrap();
        let mut successor = state.context.clone().unwrap();
        successor.generation += 1;
        edit_command(&mut state, "retry later");
        drop(suspend_context(&mut state));
        drop(set_context(&mut state, Some(successor.clone())));
        // No async task is polled. Supply the owned directory result as fixture
        // state, then drive real admission and a matching failed completion.
        state.pending = None;
        state.needs_refresh = false;
        state.hosts = vec![host.clone()];
        state.selected = Some(HostKey::of(&host));
        drop(update(
            &mut state,
            Message::Connect(ConnectIntent {
                context: successor.clone(),
                host: host.clone(),
            }),
        ));
        let serial = state.pending.as_ref().unwrap().serial;
        drop(update(
            &mut state,
            Message::Opened(
                serial,
                successor,
                host.clone(),
                OwnedCompletion::new(Err(transport::OpenFailure {
                    message: "owned fixture connection failed".into(),
                    cleanup: None,
                })),
            ),
        ));
        assert_eq!(state.retained_commands.len(), 1);
        assert_eq!(
            command::draft_text(&state.retained_commands[&HostKey::of(&host)].draft),
            "retry later"
        );
        assert!(command::is_empty(&state.command));
        assert!(state.session.is_none());
    }
}
