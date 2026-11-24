//! Built-in tunnel workspace. Provider shutdown waits for every owned operation.
use super::{
    Context,
    tunnels_core::{Engine, Forward, OwnedTunnel, Publish, RemoteTunnel, Snapshot},
};
use crate::app::semantics::{self, Accessibility};
use crate::app::{
    keyboard, primary_button_style, subtle_button_style, surface_style, text_input_style,
};
use centeral_sdk::protocol::TunnelTransport;
use iced::widget::{
    Space, button, column, container, responsive, row, rule, scrollable, text, text_input,
};
use iced::{Element, Length, Subscription, Task};
use iced_winit::accessibility::{GroupRole, TextRole};
use std::{collections::HashMap, time::Duration};
#[path = "tunnels_semantics.rs"]
mod semantic_adapter;
pub use semantic_adapter::{SemanticFieldId, SemanticFieldTarget, SemanticTarget};
pub use semantic_adapter::{
    resolve_semantic, semantic_field_enabled, semantic_field_resolve, semantic_field_value,
    semantic_revision,
};

#[derive(Clone, Debug)]
pub enum Command {
    Refresh,
    Retry,
    NewService,
    CancelDraft,
    Name(String),
    Host(String),
    Port(String),
    Transport(TunnelTransport),
    Group(Option<String>),
    Publish,
    ConfirmRemove(String),
    CancelRemove,
    Remove(String),
    Open(RemoteTunnel),
    ViewSharedServices(RemoteTunnel),
    ToggleRemoteDetails(RemoteTunnel),
    CloseForward(String),
    RetryForward(String),
    CopyAddress { id: String, address: String },
    DismissError,
}

#[derive(Clone, Debug)]
pub struct CloseAttempt(std::sync::Arc<()>);

impl CloseAttempt {
    fn new() -> Self {
        Self(std::sync::Arc::new(()))
    }
    fn same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Action {
        epoch: u64,
        command: Command,
    },
    Tick(u64),
    Opened {
        request: u64,
        result: Result<Engine, String>,
    },
    Completed {
        request: u64,
        snapshot: Option<Snapshot>,
        error: Option<String>,
    },
    Closed {
        request: u64,
        attempt: CloseAttempt,
        result: Result<(), String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    Open,
    Refresh,
    Publish,
    Remove,
    Connect,
    CloseForward,
    Shutdown,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    request: u64,
    kind: JobKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Draft {
    name: String,
    host: String,
    port: String,
    transport: TunnelTransport,
    group_id: Option<String>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: "127.0.0.1".into(),
            port: String::new(),
            transport: TunnelTransport::Tcp,
            group_id: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PresentationAvailability {
    connected: bool,
    accepts_actions: bool,
    ready: bool,
    editable: bool,
}

#[derive(Default)]
pub struct State {
    desired: Option<Context>,
    current: Option<Context>,
    engine: Option<Engine>,
    active: Option<Pending>,
    close_attempt: Option<CloseAttempt>,
    sequence: u64,
    epoch: u64,
    semantic_revision: u64,
    // Sticky: never reuse an exhausted epoch, request, or semantic identity.
    identity_exhausted: bool,
    snapshot: Snapshot,
    error: Option<String>,
    shutdown_error: Option<String>,
    notice: Option<String>,
    needs_retry: bool,
    draft_open: bool,
    draft: Draft,
    draft_account: Option<String>,
    retained_draft: bool,
    publication_snapshot_unknown: bool,
    remove_confirmation: Option<String>,
    expanded_remote_details: Option<RemoteTunnel>,
    // A CPU widget fixture may show the normal form without owning a Provider.
    // This override is consumed only by view; action admission stays unchanged.
    #[cfg(test)]
    presentation_override: Option<PresentationAvailability>,
}

impl State {
    fn presentation_availability(&self) -> PresentationAvailability {
        #[cfg(test)]
        if let Some(availability) = self.presentation_override {
            return availability;
        }
        PresentationAvailability {
            connected: self.engine.is_some(),
            accepts_actions: self.accepts_actions(),
            ready: self.ready(),
            editable: self.editable(),
        }
    }

    fn accepts_actions(&self) -> bool {
        !self.identity_exhausted
            && self.desired.is_some()
            && self.desired == self.current
            && self.engine.is_some()
            && self.close_attempt.is_none()
            && !self.needs_retry
    }

    fn ready(&self) -> bool {
        self.accepts_actions() && self.active.is_none()
    }

    fn unique_forward(&self, id: &str) -> Option<&Forward> {
        let mut rows = self.snapshot.forwards.iter().filter(|row| row.id == id);
        let row = rows.next()?;
        rows.next().is_none().then_some(row)
    }

    fn can_copy_forward(&self, id: &str, address: &str) -> bool {
        self.accepts_actions()
            && !self.draft_open
            && self
                .unique_forward(id)
                .is_some_and(|row| row.address_available && forward_address(row) == address)
    }

    // Identity disclosure is local UI state; it never admits Provider work.
    fn remote_details_current(&self, expected: &RemoteTunnel) -> bool {
        !self.identity_exhausted
            && self.desired.is_some()
            && self.desired == self.current
            && !self.draft_open
            && self
                .snapshot
                .remote
                .iter()
                .filter(|row| *row == expected)
                .count()
                == 1
    }

    fn remote_details_allowed(&self, expected: &RemoteTunnel) -> bool {
        self.remote_details_current(expected) && self.active.is_none()
    }

    fn shared_services_target(&self) -> Option<&RemoteTunnel> {
        if self.identity_exhausted
            || self.desired.is_none()
            || self.desired != self.current
            || self.draft_open
            || self.needs_retry
        {
            return None;
        }
        // Count uniqueness by the widget identity, which does not include the
        // tunnel ID. Then use snapshot order, independent of hash-map order.
        let mut unique = HashMap::with_capacity(self.snapshot.remote.len());
        for remote in &self.snapshot.remote {
            unique
                .entry(remote_details_identity(remote))
                .and_modify(|entry| *entry = false)
                .or_insert(true);
        }
        self.snapshot
            .remote
            .iter()
            .find(|row| unique[&remote_details_identity(row)])
    }

    fn can_view_shared_services(&self, expected: &RemoteTunnel) -> bool {
        self.active.is_none() && self.shared_services_target() == Some(expected)
    }

    fn publication_blocked(&self) -> bool {
        self.publication_snapshot_unknown
            || self
                .snapshot
                .owned
                .iter()
                .any(|service| !service.active || service.cleanup_error.is_some())
    }

    fn editable(&self) -> bool {
        self.accepts_actions()
            && self
                .active
                .is_none_or(|pending| pending.kind == JobKind::Refresh)
    }

    fn begin(&mut self, kind: JobKind) -> Option<u64> {
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.identity_exhausted = true;
            let error = "Tunnel request identity exhausted; the original owner is retained.";
            self.error = Some(error.into());
            if self.engine.is_some() {
                self.shutdown_error.get_or_insert_with(|| error.into());
            }
            self.needs_retry = true;
            return None;
        };
        self.sequence = sequence;
        self.active = Some(Pending {
            request: self.sequence,
            kind,
        });
        Some(self.sequence)
    }

    fn take_completion(&mut self, request: u64, kind: Option<JobKind>) -> Option<JobKind> {
        let pending = self.active?;
        if pending.request != request || kind.is_some_and(|kind| kind != pending.kind) {
            return None;
        }
        self.active = None;
        Some(pending.kind)
    }
    fn begin_close(&mut self) -> (u64, CloseAttempt) {
        let attempt = CloseAttempt::new();
        // This scalar is only a busy marker. Retained allocation identity binds
        // the receipt without consuming or recycling an ordinary operation ID.
        let request = self.sequence;
        self.active = Some(Pending {
            request,
            kind: JobKind::Shutdown,
        });
        self.close_attempt = Some(attempt.clone());
        (request, attempt)
    }
    fn take_close(&mut self, request: u64, attempt: &CloseAttempt) -> bool {
        if !self
            .close_attempt
            .as_ref()
            .is_some_and(|owned| owned.same(attempt))
            || self
                .take_completion(request, Some(JobKind::Shutdown))
                .is_none()
        {
            return false;
        }
        self.close_attempt = None;
        true
    }

    fn action(&self, command: Command) -> Message {
        Message::Action {
            epoch: self.epoch,
            command,
        }
    }

    fn id(&self, key: &str) -> String {
        format!("feature-tunnels:{}:{key}", self.epoch)
    }
}

fn forward_address(forward: &Forward) -> String {
    format!("{}:{}", forward.host, forward.port)
}

/// A new account or Provider generation closes the previous feature before opening.
pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let task = set_context_inner(state, context);
    semantic_adapter::invalidate_if_changed(state, before);
    task
}

fn set_context_inner(state: &mut State, context: Option<Context>) -> Task<Message> {
    if context.is_none() {
        // Explicit logout discards a suspended form even when admission is
        // already closed by a preceding automatic Provider restart.
        clear_draft(state);
    } else if state.desired == context {
        return Task::none();
    } else if state.draft_account.as_deref()
        != context.as_ref().map(|context| context.account_id.as_str())
    {
        clear_draft(state);
    }
    if state.desired == context {
        return Task::none();
    }
    change_context(state, context)
}

/// Drain the old Provider normally while retaining this account's unsaved form.
pub fn suspend_context(state: &mut State) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let task = suspend_context_inner(state);
    semantic_adapter::invalidate_if_changed(state, before);
    task
}

fn suspend_context_inner(state: &mut State) -> Task<Message> {
    let Some(context) = state.desired.as_ref() else {
        return Task::none();
    };
    if state.draft_open || state.retained_draft {
        state.draft_account = Some(context.account_id.clone());
    }
    change_context(state, None)
}

fn clear_draft(state: &mut State) {
    state.draft_open = false;
    state.draft = Draft::default();
    state.draft_account = None;
    state.retained_draft = false;
    state.publication_snapshot_unknown = false;
}

fn cancel_draft(state: &mut State) -> Task<Message> {
    clear_draft(state);
    state.error = None;
    keyboard::focus_if_present(state.id("new"))
}

fn change_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    match state.epoch.checked_add(1) {
        Some(epoch) => state.epoch = epoch,
        None => state.identity_exhausted = true,
    }
    state.desired = context;
    state.remove_confirmation = None;
    state.expanded_remote_details = None;
    state.notice = None;
    state.error = state.identity_exhausted.then(|| {
        "Tunnel view identity exhausted; new actions are disabled until the workspace restarts."
            .into()
    });
    state.needs_retry = false;
    advance_context(state)
}

fn advance_context(state: &mut State) -> Task<Message> {
    if state.active.is_some() || state.close_attempt.is_some() || state.needs_retry {
        return Task::none();
    }
    if state.current != state.desired || state.identity_exhausted {
        if let Some(engine) = state.engine.clone() {
            let (request, attempt) = state.begin_close();
            return Task::perform(async move { engine.shutdown().await }, move |result| {
                Message::Closed {
                    request,
                    attempt: attempt.clone(),
                    result,
                }
            });
        }
        state.current = None;
        state.snapshot = Snapshot::default();
        state.expanded_remote_details = None;
    }
    if state.engine.is_none() && !state.identity_exhausted {
        let Some(context) = state.desired.clone() else {
            state.current = None;
            return Task::none();
        };
        let Some(request) = state.begin(JobKind::Open) else {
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

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let was_refreshing = refreshing(state);
    let task = update_inner(state, message);
    semantic_adapter::invalidate_if_changed(state, before);
    Task::batch([task, reveal_after_refresh_transition(state, was_refreshing)])
}

fn refreshing(state: &State) -> bool {
    state
        .active
        .is_some_and(|pending| pending.kind == JobKind::Refresh)
}

fn reveal_after_refresh_transition(state: &State, was_refreshing: bool) -> Task<Message> {
    if was_refreshing != refreshing(state) {
        // Refresh feedback changes the list geometry. Keep its current focus
        // visible without choosing a control or touching another pane's focus.
        keyboard::reveal_focused(Some(iced::widget::Id::from(state.id("list-scope"))))
    } else {
        Task::none()
    }
}

fn update_inner(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::Opened { request, result } => {
            if state
                .take_completion(request, Some(JobKind::Open))
                .is_none()
            {
                return Task::none();
            }
            match result {
                Ok(engine) => {
                    state.engine = Some(engine);
                    if state.current == state.desired && !state.identity_exhausted {
                        return start(state, Operation::Refresh);
                    }
                }
                Err(error) => {
                    let still_requested = state.current == state.desired;
                    state.current = None;
                    if still_requested {
                        state.error = Some(error);
                        state.needs_retry = true;
                    }
                }
            }
            advance_context(state)
        }
        Message::Completed {
            request,
            snapshot,
            error,
        } => {
            if state
                .active
                .is_none_or(|pending| matches!(pending.kind, JobKind::Open | JobKind::Shutdown))
            {
                return Task::none();
            }
            let Some(kind) = state.take_completion(request, None) else {
                return Task::none();
            };
            let snapshot_received = snapshot.is_some();
            let succeeded = error.is_none();
            let preserved_draft_matches = state.current.as_ref().is_some_and(|context| {
                state.draft_account.as_deref() == Some(context.account_id.as_str())
            });
            if kind == JobKind::Publish
                && (state.current == state.desired || preserved_draft_matches)
            {
                // Completion belongs to the admitted operation, including one
                // that finishes while a same-account restart is draining it.
                if succeeded {
                    clear_draft(state);
                } else {
                    state.draft_open = false;
                    state.retained_draft = true;
                    state.publication_snapshot_unknown = !snapshot_received;
                    state.draft_account = state
                        .current
                        .as_ref()
                        .map(|context| context.account_id.clone());
                }
            }
            if state.current == state.desired {
                if let Some(snapshot) = snapshot {
                    state.snapshot = snapshot;
                    if state
                        .expanded_remote_details
                        .as_ref()
                        .is_some_and(|row| !state.remote_details_current(row))
                    {
                        state.expanded_remote_details = None;
                    }
                }
                if kind == JobKind::Refresh && succeeded && snapshot_received {
                    state.publication_snapshot_unknown = false;
                }
                if kind != JobKind::Refresh || error.is_some() {
                    state.error = error;
                }
                if succeeded {
                    match kind {
                        JobKind::Publish => {
                            state.notice = Some(
                                "Service published. It stays available while Centeral is running."
                                    .into(),
                            );
                        }
                        JobKind::Remove => {
                            state.remove_confirmation = None;
                            state.notice = Some("Service stopped.".into());
                        }
                        JobKind::Connect => {
                            state.notice = Some(
                                "Local port opened. Connect your clients to the address below."
                                    .into(),
                            );
                        }
                        JobKind::CloseForward => {
                            state.notice = Some("Listener operation finished.".into());
                        }
                        _ => {}
                    }
                }
            }
            advance_context(state)
        }
        Message::Closed {
            request,
            attempt,
            result,
        } => {
            if !state.take_close(request, &attempt) {
                return Task::none();
            }
            match result {
                Ok(()) => {
                    state.engine = None;
                    state.current = None;
                    state.snapshot = Snapshot::default();
                    state.expanded_remote_details = None;
                    state.error = None;
                    state.shutdown_error = None;
                    advance_context(state)
                }
                Err(error) => {
                    // Retain the exact pinned engine, workspace lock and cleanup
                    // ownership. Task completion is not socket closure.
                    state.error = Some(format!("Tunnel cleanup is unfinished: {error}"));
                    state.shutdown_error = state.error.clone();
                    state.needs_retry = true;
                    Task::none()
                }
            }
        }
        Message::Tick(epoch)
            if epoch == state.epoch
                && state.ready()
                && !state.draft_open
                && state.remove_confirmation.is_none()
                && !state.snapshot.forwards.is_empty() =>
        {
            start(state, Operation::Refresh)
        }
        Message::Tick(_) => Task::none(),
        Message::Action { epoch, command } if epoch == state.epoch && !state.identity_exhausted => {
            command_update(state, command)
        }
        Message::Action { .. } => Task::none(),
    }
}

fn command_update(state: &mut State, command: Command) -> Task<Message> {
    match command {
        Command::ViewSharedServices(remote) if state.can_view_shared_services(&remote) => {
            // Focus the non-network Details action. Opening a port still
            // requires a separate action on its own bound control.
            keyboard::focus_if_present(state.id(&remote_details_key(&remote)))
        }
        Command::ToggleRemoteDetails(remote) if state.remote_details_allowed(&remote) => {
            let control = state.id(&remote_details_key(&remote));
            state.expanded_remote_details =
                (state.expanded_remote_details.as_ref() != Some(&remote)).then_some(remote);
            // Reveal the same control after the preceding identity block changes.
            keyboard::focus(control)
        }
        Command::Retry if state.active.is_none() && state.desired.is_some() => {
            state.needs_retry = false;
            state.error = None;
            if state.shutdown_error.is_some() && state.engine.is_some() {
                retry_shutdown(state)
            } else if state.ready() {
                start(state, Operation::Refresh)
            } else {
                advance_context(state)
            }
        }
        Command::DismissError if !state.needs_retry => {
            let invalid_field = state
                .draft_open
                .then(|| validated_publish(state).err())
                .flatten()
                .filter(|failure| state.error.as_deref() == Some(failure.message))
                .map(|failure| failure.field);
            state.error = None;
            invalid_field.map_or_else(Task::none, |field| {
                keyboard::focus_if_present(state.id(field))
            })
        }
        Command::Name(value) if state.editable() && state.draft_open => {
            state.draft.name = value;
            Task::none()
        }
        Command::Host(value) if state.editable() && state.draft_open => {
            state.draft.host = value;
            Task::none()
        }
        Command::Port(value) if state.editable() && state.draft_open => {
            state.draft.port = value;
            Task::none()
        }
        Command::Transport(value) if state.editable() && state.draft_open => {
            state.draft.transport = value;
            Task::none()
        }
        Command::Group(value) if state.editable() && state.draft_open => {
            state.draft.group_id = value;
            Task::none()
        }
        Command::CancelDraft if state.editable() => cancel_draft(state),
        Command::CancelRemove if state.editable() => {
            state.remove_confirmation = None;
            Task::none()
        }
        Command::CopyAddress { id, address } if state.can_copy_forward(&id, &address) => {
            iced::clipboard::write(address)
        }
        _ if !state.ready() => Task::none(),
        Command::Refresh => start(state, Operation::Refresh),
        Command::NewService if !state.publication_blocked() => {
            state.draft_open = true;
            state.draft_account = state
                .desired
                .as_ref()
                .map(|context| context.account_id.clone());
            if !state.retained_draft {
                state.draft = Draft::default();
            }
            state.remove_confirmation = None;
            state.error = None;
            state.notice = None;
            keyboard::focus(state.id("name"))
        }
        Command::Publish if state.draft_open && !state.publication_blocked() => {
            publish_draft(state)
        }
        Command::ConfirmRemove(id) => {
            if state
                .snapshot
                .owned
                .iter()
                .any(|service| service.service_id == id)
            {
                state.remove_confirmation = Some(id);
                state.error = None;
            }
            Task::none()
        }
        Command::Remove(id) if state.remove_confirmation.as_deref() == Some(id.as_str()) => {
            start(state, Operation::Remove(id))
        }
        Command::Open(remote) => {
            let current = state.snapshot.remote.iter().any(|item| {
                item.account_id == remote.account_id
                    && item.device_id == remote.device_id
                    && item.service_id == remote.service_id
                    && item.tunnel_id == remote.tunnel_id
                    && item.transport == remote.transport
            });
            if current {
                start(state, Operation::Connect(remote))
            } else {
                Task::none()
            }
        }
        Command::RetryForward(id) => {
            if state
                .snapshot
                .forwards
                .iter()
                .any(|forward| forward.id == id && forward.can_retry)
            {
                start(state, Operation::RetryForward(id))
            } else {
                Task::none()
            }
        }
        Command::CloseForward(id) => {
            if state
                .snapshot
                .forwards
                .iter()
                .any(|forward| forward.id == id)
            {
                start(state, Operation::CloseForward(id))
            } else {
                Task::none()
            }
        }
        _ => Task::none(),
    }
}

enum Operation {
    Refresh,
    Publish(Publish),
    Remove(String),
    Connect(RemoteTunnel),
    CloseForward(String),
    RetryForward(String),
}

fn start(state: &mut State, operation: Operation) -> Task<Message> {
    if state.identity_exhausted || state.active.is_some() || state.current != state.desired {
        return Task::none();
    }
    let Some(engine) = state.engine.clone() else {
        return Task::none();
    };
    let kind = match &operation {
        Operation::Refresh => JobKind::Refresh,
        Operation::Publish(_) => JobKind::Publish,
        Operation::Remove(_) => JobKind::Remove,
        Operation::Connect(_) => JobKind::Connect,
        Operation::CloseForward(_) => JobKind::CloseForward,
        Operation::RetryForward(_) => JobKind::Connect,
    };
    let Some(request) = state.begin(kind) else {
        return Task::none();
    };
    if kind != JobKind::Refresh {
        state.error = None;
        state.notice = None;
    }
    Task::perform(
        async move {
            let result = match operation {
                Operation::Refresh => engine.snapshot().await,
                Operation::Publish(publish) => engine.publish(publish).await,
                Operation::Remove(id) => engine.remove(id).await,
                Operation::Connect(remote) => engine.connect_remote(remote).await,
                Operation::CloseForward(id) => engine.close_forward(id).await,
                Operation::RetryForward(id) => engine.retry_forward(id).await,
            };
            match result {
                Ok(snapshot) => (Some(snapshot), None),
                Err(error) => {
                    // A failed publication may still own a tunnel or retirement.
                    // Keep its row visible without replacing the original error.
                    let snapshot = if kind == JobKind::Refresh {
                        None
                    } else {
                        engine.snapshot().await.ok()
                    };
                    (snapshot, Some(error))
                }
            }
        },
        move |(snapshot, error)| Message::Completed {
            request,
            snapshot,
            error,
        },
    )
}

fn publish_draft(state: &mut State) -> Task<Message> {
    match validated_publish(state) {
        Ok(publish) => start(state, Operation::Publish(publish)),
        Err(failure) => {
            state.error = Some(failure.message.into());
            // Reveal the whole feedback card, not just its focused Dismiss action.
            keyboard::focus_if_present(state.id("error-action")).chain(
                iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        iced::widget::Id::from(state.id("draft-body")),
                        scrollable::AbsoluteOffset {
                            x: Some(0.0),
                            y: Some(0.0),
                        },
                    ),
                ),
            )
        }
    }
}

struct PublishValidationFailure {
    message: &'static str,
    field: &'static str,
}

fn validated_publish(state: &State) -> Result<Publish, PublishValidationFailure> {
    let name = state.draft.name.trim();
    let host = state.draft.host.trim();
    if name.is_empty() {
        return Err(PublishValidationFailure {
            message: "Enter a service name.",
            field: "name",
        });
    }
    if name.chars().count() > 240 || name.len() > 256 || name.chars().any(char::is_control) {
        return Err(PublishValidationFailure {
            message: "That service name is too long. Use a shorter name.",
            field: "name",
        });
    }
    if host.is_empty()
        || host.len() > 253
        || host
            .chars()
            .any(|value| value.is_whitespace() || value.is_control())
    {
        return Err(PublishValidationFailure {
            message: "Enter a host name or IP address without spaces.",
            field: "host",
        });
    }
    let port = state
        .draft
        .port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or(PublishValidationFailure {
            message: "Enter a port between 1 and 65535.",
            field: "port",
        })?;
    if let Some(group_id) = &state.draft.group_id
        && !state
            .snapshot
            .groups
            .iter()
            .any(|group| &group.id == group_id)
    {
        return Err(PublishValidationFailure {
            message: "That group is no longer available. Choose another group or only your devices.",
            field: "own-devices",
        });
    }
    Ok(Publish {
        name: name.into(),
        host: host.into(),
        port,
        transport: state.draft.transport,
        group_id: state.draft.group_id.clone(),
    })
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if state.desired.is_some() && !state.snapshot.forwards.is_empty() {
        iced::time::every(Duration::from_secs(2))
            .with(state.epoch)
            .map(|(epoch, _)| Message::Tick(epoch))
    } else {
        Subscription::none()
    }
}

pub fn is_quiescent(state: &State) -> bool {
    state.active.is_none()
        && state.close_attempt.is_none()
        && !(state.engine.is_some() && state.shutdown_error.is_some())
}

pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    if state.active.is_some() || state.close_attempt.is_some() || state.shutdown_error.is_none() {
        return Task::none();
    }
    let Some(engine) = state.engine.clone() else {
        return Task::none();
    };
    state.needs_retry = false;
    let (request, attempt) = state.begin_close();
    Task::perform(async move { engine.shutdown().await }, move |result| {
        Message::Closed {
            request,
            attempt: attempt.clone(),
            result,
        }
    })
}

pub fn shutdown_error(state: &State) -> Option<&str> {
    state.shutdown_error.as_deref()
}

// Retain the full feature header for the embedded-layout comparison.
#[cfg(test)]
pub fn view<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    view_with_header(state, owner, false)
}

/// The main workspace already supplies Network and its selected tab.
pub fn view_embedded<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    view_with_header(state, owner, true)
}

fn view_with_header<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    embedded: bool,
) -> Element<'a, Message> {
    let availability = state.presentation_availability();
    let ready = availability.ready;
    let mut page = column![
        row![
            iced::widget::Column::from_vec(vec![
                if embedded {
                    Space::new().height(0).into()
                } else {
                    semantic_adapter::label(
                        state,
                        "text-0",
                        TextRole::Heading,
                        "Connect your services".to_string(),
                        false,
                        text("Connect your services").size(24),
                    )
                },
                if let Some(first) = state.shared_services_target() {
                    let label = format!("View shared services ({})", state.snapshot.remote.len());
                    control_with_visual_label(
                        state,
                        owner,
                        "view-shared",
                        label.clone(),
                        Some(label),
                        state
                            .active
                            .is_none()
                            .then(|| state.action(Command::ViewSharedServices(first.clone()))),
                        false,
                    )
                } else {
                    semantic_adapter::label(
                        state,
                        "text-1",
                        TextRole::Paragraph,
                        "Publish a local service or open a shared port.".to_string(),
                        false,
                        text("Publish a local service or open a shared port.").size(14),
                    )
                },
            ])
            .spacing(if embedded { 0 } else { 6 })
            .width(Length::Fill),
            control(
                state,
                owner,
                "refresh",
                "Refresh",
                ready.then(|| state.action(Command::Refresh)),
                false
            ),
        ]
        .spacing(12),
    ]
    .spacing(14);
    let mut feedback = column![].spacing(12);

    if let Some(error) = &state.error {
        let mut error_view = column![semantic_adapter::label(
            state,
            "text-2",
            TextRole::Status,
            (error).to_string(),
            true,
            text(error)
                .size(14)
                .style(super::super::error_status_text_style)
        )]
        .spacing(8);
        if state.needs_retry && state.desired.is_none() {
            error_view = error_view.push(semantic_adapter::label(
                state,
                "text-3",
                TextRole::Status,
                ("Unfinished cleanup will be retried when this account reconnects.").to_string(),
                false,
                text("Unfinished cleanup will be retried when this account reconnects.").size(13),
            ));
        } else {
            let action = if state.needs_retry {
                state.active.is_none().then(|| state.action(Command::Retry))
            } else {
                Some(state.action(Command::DismissError))
            };
            error_view = error_view.push(control(
                state,
                owner,
                "error-action",
                if state.needs_retry {
                    "Retry connection"
                } else {
                    "Dismiss"
                },
                action,
                false,
            ));
        }
        feedback = feedback.push(
            container(error_view)
                .padding(12)
                .width(Length::Fill)
                .style(surface_style),
        );
    } else if let Some(notice) = &state.notice {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "text-4",
            TextRole::Status,
            (notice).to_string(),
            true,
            text(notice).size(14),
        ));
    }
    if let Some(pending) = state.active {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "text-5",
            TextRole::Status,
            (match pending.kind {
                JobKind::Open => "Connecting to Centeral...",
                JobKind::Refresh => "Refreshing services...",
                JobKind::Publish => "Publishing service...",
                JobKind::Remove => "Stopping service...",
                JobKind::Connect => "Opening local port...",
                JobKind::CloseForward => "Closing local port...",
                JobKind::Shutdown => "Closing tunnels before leaving this account...",
            })
            .to_string(),
            false,
            text(match pending.kind {
                JobKind::Open => "Connecting to Centeral...",
                JobKind::Refresh => "Refreshing services...",
                JobKind::Publish => "Publishing service...",
                JobKind::Remove => "Stopping service...",
                JobKind::Connect => "Opening local port...",
                JobKind::CloseForward => "Closing local port...",
                JobKind::Shutdown => "Closing tunnels before leaving this account...",
            })
            .size(13),
        ));
    }

    if state.desired.is_none() {
        let caption = if is_quiescent(state) {
            "Sign in to publish and connect to services."
        } else {
            "Finishing the current account's tunnel cleanup."
        };
        return page
            .push(
                scrollable(feedback.push(semantic_adapter::label(
                    state,
                    "text-6",
                    TextRole::Status,
                    (caption).to_string(),
                    false,
                    text(caption),
                )))
                .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    }
    if !availability.connected {
        return page
            .push(
                scrollable(feedback.push(semantic_adapter::label(
                    state,
                    "text-7",
                    TextRole::Status,
                    ("Connect to Centeral before publishing or opening services.").to_string(),
                    false,
                    text("Connect to Centeral before publishing or opening services.").size(14),
                )))
                .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    }
    if let Some(warning) = &state.snapshot.warning {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "text-8",
            TextRole::Status,
            (warning).to_string(),
            true,
            text(warning)
                .size(14)
                .style(super::super::error_status_text_style),
        ));
    }

    let has_feedback = state.error.is_some()
        || state.notice.is_some()
        || state.active.is_some()
        || state.snapshot.warning.is_some();
    if state.draft_open {
        // Keep the draft at a fixed child index when feedback appears or clears.
        // Column::from_vec retains the empty slot, unlike push/column!.
        let content = iced::widget::Column::from_vec(vec![
            feedback.into(),
            draft_view(state, owner, availability),
        ])
        .width(Length::Fill)
        .spacing(if has_feedback { 12 } else { 0 });
        page = page.push(
            scrollable(content)
                .id(iced::widget::Id::from(state.id("draft-body")))
                .spacing(4)
                .height(Length::Fill),
        );
        page = page.push(
            row![
                Space::new().width(Length::Fill),
                control(
                    state,
                    owner,
                    "cancel-publish",
                    "Cancel",
                    availability
                        .editable
                        .then(|| state.action(Command::CancelDraft)),
                    false
                ),
                control(
                    state,
                    owner,
                    "publish",
                    "Publish service",
                    (ready && !state.publication_blocked()).then(|| state.action(Command::Publish)),
                    true
                ),
            ]
            .spacing(10),
        );
        return page.width(Length::Fill).height(Length::Fill).into();
    }

    let mut content = column![row![
            semantic_adapter::label(state, "text-9", TextRole::Heading, ("LOCAL SERVICES").to_string(), false, text("LOCAL SERVICES").size(12).width(Length::Fill)),
            control(state, owner, "new", if state.retained_draft { "Resume service draft" } else { "Publish service" }, (ready && !state.publication_blocked()).then(|| state.action(Command::NewService)), true),
        ].spacing(12)]
        .spacing(12)
        .push(semantic_adapter::label(state, "text-10", TextRole::Paragraph, ("Available only while Centeral is running. Your linked devices have access automatically.").to_string(), false, text("Available only while Centeral is running. Your linked devices have access automatically.").size(13)));
    if state.publication_blocked() {
        content = content.push(semantic_adapter::label(state, "text-11", TextRole::Status, (if state.publication_snapshot_unknown {
            "Refresh to check the previous publication before creating another service. Your draft is saved."
        } else {
            "Finish removing the incomplete publication below before creating another service. Your draft is saved."
        }).to_string(), false, text(if state.publication_snapshot_unknown {
            "Refresh to check the previous publication before creating another service. Your draft is saved."
        } else {
            "Finish removing the incomplete publication below before creating another service. Your draft is saved."
        }).size(14)));
    }
    if state.snapshot.owned.is_empty() {
        content = content.push(semantic_adapter::label(
            state,
            "text-12",
            TextRole::Status,
            ("No local services published.").to_string(),
            false,
            text("No local services published.").size(15),
        ));
    }
    for service in &state.snapshot.owned {
        content = content.push(semantic_adapter::group(
            state,
            &format!("owned:{}", service.service_id),
            GroupRole::Group,
            service.name.clone(),
            container(
                responsive(move |size| {
                    owned_service_body(state, owner, service, availability, size.width)
                })
                .height(Length::Shrink),
            )
            .padding(16)
            .width(Length::Fill)
            .style(container::bordered_box),
        ));
    }

    content = content
        .push(rule::horizontal(1))
        .push(semantic_adapter::label(
            state,
            "text-19",
            TextRole::Heading,
            ("LOCAL PORTS").to_string(),
            false,
            text("LOCAL PORTS").size(12),
        ));
    if state.snapshot.forwards.is_empty() {
        content = content.push(semantic_adapter::label(
            state,
            "text-20",
            TextRole::Paragraph,
            ("Open a shared service below to create a local port.").to_string(),
            false,
            text("Open a shared service below to create a local port.").size(14),
        ));
    }
    for forward in &state.snapshot.forwards {
        let address = if forward.address_available {
            forward_address(forward)
        } else {
            "No local address available".into()
        };
        let id = forward.id.clone();
        let feedback = forward
            .recorded_error
            .as_deref()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .map(|error| {
                let detail = if error == "TCP admission cancelled" {
                    "Connection setup was cancelled"
                } else {
                    error
                };
                let label = format!("Recorded connection issue · {detail}");
                semantic_adapter::label(
                    state,
                    &format!("recorded-forward-error:{id}"),
                    TextRole::Paragraph,
                    label.clone(),
                    false,
                    text(label).size(13).wrapping(text::Wrapping::WordOrGlyph),
                )
            });
        content = content.push(semantic_adapter::group(
            state,
            &format!("forward:{id}"),
            GroupRole::Group,
            forward.display_name.clone(),
            container(
                column![
                    semantic_adapter::label(
                        state,
                        &format!("forward-text-21:{id}"),
                        TextRole::Heading,
                        forward.display_name.to_string(),
                        false,
                        text(&forward.display_name).size(18)
                    ),
                    semantic_adapter::label(
                        state,
                        &format!("forward-text-22:{id}"),
                        TextRole::Paragraph,
                        (address.clone()).to_string(),
                        false,
                        text(address.clone()).size(16)
                    ),
                    semantic_adapter::label(
                        state,
                        &format!("forward-text-23:{id}"),
                        TextRole::Status,
                        forward.status.clone(),
                        false,
                        text(forward.status.clone()).size(13)
                    ),
                    row![
                        control(
                            state,
                            owner,
                            &format!("copy:{id}"),
                            "Copy address",
                            (availability.accepts_actions && forward.address_available).then(
                                || state.action(Command::CopyAddress {
                                    id: id.clone(),
                                    address
                                })
                            ),
                            false
                        ),
                        control(
                            state,
                            owner,
                            &format!("retry-forward:{id}"),
                            "Retry open",
                            (ready && forward.can_retry)
                                .then(|| state.action(Command::RetryForward(id.clone()))),
                            false
                        ),
                        control(
                            state,
                            owner,
                            &format!("close:{id}"),
                            if forward.transport == TunnelTransport::Udp {
                                "Stop local UDP port"
                            } else {
                                "Close"
                            },
                            ready.then(|| state.action(Command::CloseForward(id))),
                            false
                        ),
                    ]
                    .spacing(10),
                ]
                .extend(feedback)
                .spacing(8),
            )
            .padding(16)
            .width(Length::Fill)
            .style(container::bordered_box),
        ));
    }

    content = content
        .push(rule::horizontal(1))
        .push(semantic_adapter::label(
            state,
            "text-24",
            TextRole::Heading,
            ("SHARED SERVICES").to_string(),
            false,
            text("SHARED SERVICES").size(12),
        ))
        .push(semantic_adapter::label(
            state,
            "text-25",
            TextRole::Paragraph,
            ("A published listing does not guarantee that its device is currently online.")
                .to_string(),
            false,
            text("A published listing does not guarantee that its device is currently online.")
                .size(13),
        ));
    if state.snapshot.remote.is_empty() {
        content = content.push(semantic_adapter::label(state, "text-26", TextRole::Status, (if state.snapshot.warning.is_some() {
            "The shared service list could not be refreshed."
        } else {
            "No shared services found. Publish from another linked device, or ask a group admin to share one."
        }).to_string(), false, text(if state.snapshot.warning.is_some() {
            "The shared service list could not be refreshed."
        } else {
            "No shared services found. Publish from another linked device, or ask a group admin to share one."
        }).size(14)));
    }
    for remote in &state.snapshot.remote {
        let identity = format!(
            "{}:{}:{}",
            remote.account_id, remote.device_id, remote.service_id
        );
        let mut card = column![
            semantic_adapter::label(
                state,
                &format!("remote-text-27:{identity}"),
                TextRole::Heading,
                remote.display_name.to_string(),
                false,
                text(&remote.display_name)
                    .size(18)
                    .wrapping(text::Wrapping::WordOrGlyph)
            ),
            semantic_adapter::label(
                state,
                &format!("remote-text-28:{identity}"),
                TextRole::Paragraph,
                (format!("{} service", transport_label(remote.transport))).to_string(),
                false,
                text(format!("{} service", transport_label(remote.transport))).size(14)
            ),
            row![
                semantic_adapter::label(
                    state,
                    &format!("remote-text-29:{identity}"),
                    TextRole::Paragraph,
                    format!("Account {}", grouped_id(&remote.account_id)),
                    false,
                    text(format!("Account {}", identity_preview(&remote.account_id))).size(12)
                ),
                semantic_adapter::label(
                    state,
                    &format!("remote-text-30:{identity}"),
                    TextRole::Paragraph,
                    format!("Device {}", grouped_id(&remote.device_id)),
                    false,
                    text(format!("Device {}", identity_preview(&remote.device_id))).size(12)
                ),
            ]
            .spacing(16)
            .wrap(),
        ]
        .spacing(8);
        let expanded = state.expanded_remote_details.as_ref() == Some(remote)
            && state.remote_details_current(remote);
        let (label, visible_label) = named_service_action_labels(
            &format!("Open {} port", transport_label(remote.transport)),
            &remote.display_name,
        );
        // Keep both controls in stable slots when details or Refresh changes.
        let actions = row![
            control_with_visual_label(
                state,
                owner,
                &format!("connect:{identity}"),
                label,
                Some(visible_label),
                ready.then(|| state.action(Command::Open(remote.clone()))),
                true,
            ),
            control(
                state,
                owner,
                &remote_details_key(remote),
                if expanded { "Hide details" } else { "Details" },
                state
                    .remote_details_allowed(remote)
                    .then(|| state.action(Command::ToggleRemoteDetails(remote.clone()))),
                false,
            ),
        ]
        .spacing(8)
        .wrap();
        let details: Element<'_, Message> = if expanded {
            column![
                semantic_adapter::label(
                    state,
                    &format!("remote-account-full:{identity}"),
                    TextRole::Paragraph,
                    format!("Account {}", grouped_id(&remote.account_id)),
                    false,
                    text(format!("Account {}", grouped_id(&remote.account_id)))
                        .size(12)
                        .wrapping(text::Wrapping::WordOrGlyph)
                ),
                semantic_adapter::label(
                    state,
                    &format!("remote-device-full:{identity}"),
                    TextRole::Paragraph,
                    format!("Device {}", grouped_id(&remote.device_id)),
                    false,
                    text(format!("Device {}", grouped_id(&remote.device_id)))
                        .size(12)
                        .wrapping(text::Wrapping::WordOrGlyph)
                ),
            ]
            .spacing(8)
            .into()
        } else {
            Space::new().width(Length::Fill).height(0).into()
        };
        card = column![
            card,
            container(details).padding(iced::Padding {
                top: if expanded { 8.0 } else { 0.0 },
                ..iced::Padding::ZERO
            }),
            container(actions).padding(iced::Padding {
                top: 8.0,
                ..iced::Padding::ZERO
            }),
        ];
        if remote.transport == TunnelTransport::Udp {
            card = card.push(semantic_adapter::label(
                state,
                &format!("remote-text-31:{identity}"),
                TextRole::Paragraph,
                "Open a port for UDP apps on this device. Stop closes the local port.".to_string(),
                false,
                container(
                    text("Open a port for UDP apps on this device. Stop closes the local port.")
                        .size(13),
                )
                .padding(iced::Padding {
                    top: 8.0,
                    ..iced::Padding::ZERO
                }),
            ));
        }
        content = content.push(semantic_adapter::group(
            state,
            &format!("remote:{identity}"),
            GroupRole::Group,
            remote.display_name.clone(),
            container(card)
                .padding(16)
                .width(Length::Fill)
                .style(container::bordered_box),
        ));
    }
    // Refresh feedback must not move the service and forward widget subtrees.
    let content = iced::widget::Column::from_vec(vec![feedback.into(), content.into()])
        .width(Length::Fill)
        .spacing(if has_feedback { 12 } else { 0 });
    page.push(
        container(scrollable(content).spacing(4).height(Length::Fill))
            .id(state.id("list-scope"))
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn owned_service_body<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    service: &'a OwnedTunnel,
    availability: PresentationAvailability,
    width: f32,
) -> Element<'a, Message> {
    let id = service.service_id.clone();
    let ready = availability.ready;
    let access = service
        .group_id
        .as_deref()
        .and_then(|id| state.snapshot.groups.iter().find(|group| group.id == id))
        .map(|group| format!("Your devices and {}", group.name))
        .unwrap_or_else(|| {
            if service.group_id.is_some() {
                "Your devices and the selected group".into()
            } else {
                "Your devices".into()
            }
        });
    let compact = width < 720.0;
    let confirming = state.remove_confirmation.as_deref() == Some(id.as_str());
    let expanded = confirming || service.cleanup_error.is_some();
    let summary_width = if compact {
        width
    } else {
        (width - 144.0) * 0.6
    };
    let access_width = if compact {
        width
    } else {
        width - 144.0 - summary_width
    };
    let action_width = if compact || expanded { width } else { 144.0 };
    let gutter = if compact { 0.0 } else { 16.0 };
    let summary = column![
        semantic_adapter::label(
            state,
            &format!("owned-text-13:{id}"),
            TextRole::Heading,
            service.name.to_string(),
            false,
            text(&service.name)
                .size(18)
                .wrapping(text::Wrapping::WordOrGlyph),
        ),
        semantic_adapter::label(
            state,
            &format!("owned-text-14:{id}"),
            TextRole::Paragraph,
            format!(
                "{}  {}:{}",
                transport_label(service.transport),
                service.host,
                service.port
            ),
            false,
            text(format!(
                "{}  {}:{}",
                transport_label(service.transport),
                service.host,
                service.port
            ))
            .size(14)
            .wrapping(text::Wrapping::WordOrGlyph),
        ),
    ]
    .spacing(8);
    let mut access_column = column![semantic_adapter::label(
        state,
        &format!("owned-text-15:{id}"),
        TextRole::Paragraph,
        access.clone(),
        false,
        text(access).size(13).wrapping(text::Wrapping::WordOrGlyph),
    )]
    .spacing(8);
    if service.cleanup_error.is_none() && !service.active {
        access_column = access_column.push(semantic_adapter::label(
            state,
            &format!("owned-text-17:{id}"),
            TextRole::Status,
            "Publication is inactive.".to_string(),
            false,
            text("Publication is inactive.").size(13),
        ));
    }
    let error: Element<'a, Message> = if let Some(error) = &service.cleanup_error {
        semantic_adapter::label(
            state,
            &format!("owned-text-16:{id}"),
            TextRole::Status,
            format!("Cleanup pending: {error}"),
            true,
            text(format!("Cleanup pending: {error}"))
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(super::super::error_status_text_style),
        )
    } else {
        Space::new().width(0).height(0).into()
    };
    let actions: Element<'a, Message> = if confirming {
        let (stop_label, stop_visible) = named_service_action_labels("Stop service", &service.name);
        column![
            semantic_adapter::label(
                state,
                &format!("owned-text-18:{id}"),
                TextRole::Status,
                "Stop this service? Existing clients may disconnect.".to_string(),
                false,
                text("Stop this service? Existing clients may disconnect.").size(14),
            ),
            row![
                control(
                    state,
                    owner,
                    &format!("remove-cancel:{id}"),
                    "Keep service",
                    availability
                        .editable
                        .then(|| state.action(Command::CancelRemove)),
                    false,
                ),
                control_with_visual_label(
                    state,
                    owner,
                    &format!("remove-confirm:{id}"),
                    stop_label,
                    Some(stop_visible),
                    ready.then(|| state.action(Command::Remove(id.clone()))),
                    false,
                ),
            ]
            .spacing(10)
            .width(Length::Fill)
            .wrap()
            .vertical_spacing(10),
        ]
        .spacing(8)
        .into()
    } else {
        control(
            state,
            owner,
            &format!("remove:{id}"),
            if service.cleanup_error.is_some() {
                "Retry removal"
            } else {
                "Stop service"
            },
            ready.then(|| state.action(Command::ConfirmRemove(id.clone()))),
            false,
        )
    };
    // Keep the same widget ancestry and four slots at both widths. Only the
    // wrapping widths change, so resizing does not replace the focused action.
    iced::widget::Row::from_vec(vec![
        container(summary)
            .padding(iced::Padding {
                top: 0.0,
                right: gutter,
                bottom: 0.0,
                left: 0.0,
            })
            .width(summary_width)
            .into(),
        container(access_column)
            .padding(iced::Padding {
                top: 0.0,
                right: gutter,
                bottom: 0.0,
                left: 0.0,
            })
            .width(access_width)
            .into(),
        container(error)
            .width(if service.cleanup_error.is_some() {
                width
            } else {
                0.0
            })
            .into(),
        container(actions)
            .width(action_width)
            .align_x(if compact || expanded {
                iced::alignment::Horizontal::Left
            } else {
                iced::alignment::Horizontal::Right
            })
            .into(),
    ])
    .width(Length::Fill)
    .spacing(0)
    .align_y(iced::alignment::Vertical::Center)
    .wrap()
    .vertical_spacing(8)
    .into()
}

fn draft_endpoint_fields<'a>(
    state: &'a State,
    owner: &Accessibility,
    availability: PresentationAvailability,
    width: f32,
) -> Element<'a, Message> {
    let editable = availability.editable;
    let epoch = state.epoch;
    let host = text_input("127.0.0.1", &state.draft.host)
        .id(state.id("host"))
        .style(text_input_style)
        .on_input_maybe(editable.then_some(move |value| Message::Action {
            epoch,
            command: Command::Host(value),
        }));
    let port = text_input("8080", &state.draft.port)
        .id(state.id("port"))
        .style(text_input_style)
        .on_input_maybe(editable.then_some(move |value| Message::Action {
            epoch,
            command: Command::Port(value),
        }))
        .on_submit_maybe(availability.ready.then(|| state.action(Command::Publish)));
    let host = semantic_adapter::field_widget(state, owner, SemanticFieldId::Host, host);
    let port = semantic_adapter::field_widget(state, owner, SemanticFieldId::Port, port);
    // These are form-inner widths; draft_view's existing padding is outside
    // the Responsive. Keep the same two child columns when they stack.
    let paired = width >= 600.0;
    let port_width = if paired { 144.0 } else { width };
    let host_width = if paired {
        width - port_width - 16.0
    } else {
        width
    };
    row![
        column![
            semantic_adapter::label(
                state,
                "text-34",
                TextRole::Label,
                ("Local host").to_string(),
                false,
                text("Local host").size(13)
            ),
            host,
        ]
        .spacing(10)
        .width(host_width),
        column![
            semantic_adapter::label(
                state,
                "text-35",
                TextRole::Label,
                ("Port").to_string(),
                false,
                text("Port").size(13)
            ),
            port,
        ]
        .spacing(10)
        .width(port_width),
    ]
    .spacing(16)
    .width(Length::Fill)
    .wrap()
    .vertical_spacing(10)
    .into()
}

fn draft_view<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    availability: PresentationAvailability,
) -> Element<'a, Message> {
    let editable = availability.editable;
    let epoch = state.epoch;
    let name = text_input("For example, Development server", &state.draft.name)
        .id(state.id("name"))
        .style(text_input_style)
        .on_input_maybe(editable.then_some(move |value| Message::Action {
            epoch,
            command: Command::Name(value),
        }));
    let name = semantic_adapter::field_widget(state, owner, SemanticFieldId::Name, name);
    let mut form = column![
        semantic_adapter::label(
            state,
            "text-32",
            TextRole::Heading,
            ("Publish a service").to_string(),
            false,
            text("Publish a service").size(20)
        ),
        semantic_adapter::label(
            state,
            "text-33",
            TextRole::Label,
            ("Name").to_string(),
            false,
            text("Name").size(13)
        ),
        name,
        responsive(move |size| { draft_endpoint_fields(state, owner, availability, size.width) })
            .width(Length::Fill)
            .height(Length::Shrink),
        semantic_adapter::label(
            state,
            "text-36",
            TextRole::Heading,
            ("Protocol").to_string(),
            false,
            text("Protocol").size(13)
        ),
        row![
            control(
                state,
                owner,
                "tcp",
                "TCP",
                editable.then(|| state.action(Command::Transport(TunnelTransport::Tcp))),
                state.draft.transport == TunnelTransport::Tcp
            ),
            control(
                state,
                owner,
                "udp",
                "UDP",
                editable.then(|| state.action(Command::Transport(TunnelTransport::Udp))),
                state.draft.transport == TunnelTransport::Udp
            ),
        ]
        .spacing(10),
        semantic_adapter::label(
            state,
            "text-37",
            TextRole::Heading,
            ("Access").to_string(),
            false,
            text("Access").size(13)
        ),
        control(
            state,
            owner,
            "own-devices",
            "Only my devices",
            editable.then(|| state.action(Command::Group(None))),
            state.draft.group_id.is_none()
        ),
    ]
    .spacing(10);
    for group in &state.snapshot.groups {
        form = form.push(control(
            state,
            owner,
            &format!("group:{}", group.id),
            format!("My devices and {}", group.name),
            editable.then(|| state.action(Command::Group(Some(group.id.clone())))),
            state.draft.group_id.as_ref() == Some(&group.id),
        ));
    }
    if let Some(group_id) = &state.draft.group_id
        && !state
            .snapshot
            .groups
            .iter()
            .any(|group| &group.id == group_id)
    {
        form = form.push(semantic_adapter::label(
            state,
            "text-38",
            TextRole::Status,
            ("The selected group is unavailable. Choose access again.").to_string(),
            true,
            text("The selected group is unavailable. Choose access again.")
                .size(13)
                .style(super::super::error_status_text_style),
        ));
    }
    let form = form.push(semantic_adapter::label(state, "text-39", TextRole::Paragraph, ("The host and port stay on this device. Sharing exposes access to that service, not to every service on the device.").to_string(), false, text("The host and port stay on this device. Sharing exposes access to that service, not to every service on the device.").size(13)))
        .padding([4, 2]).width(Length::Fill);
    semantic_adapter::group(
        state,
        "draft",
        GroupRole::Group,
        "Publish a service".into(),
        form,
    )
}

fn control(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: impl Into<String>,
    action: Option<Message>,
    primary: bool,
) -> Element<'static, Message> {
    control_with_visual_label(state, owner, key, label, None, action, primary)
}

fn control_with_visual_label(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: impl Into<String>,
    visible_label: Option<String>,
    action: Option<Message>,
    primary: bool,
) -> Element<'static, Message> {
    let label = label.into();
    let label_text = match visible_label {
        Some(visible) => text(visible).size(14).wrapping(text::Wrapping::WordOrGlyph),
        None => text(label.clone()).size(14),
    };
    let metadata = semantic_adapter::control_metadata(state, key);
    let target = action
        .as_ref()
        .and_then(|message| semantic_adapter::control_target(state, message));
    let content = button(label_text)
        .padding([9, 14])
        .on_press_maybe(action.clone())
        .style(move |theme, status| {
            if primary {
                primary_button_style(theme, status)
            } else {
                subtle_button_style(theme, status)
            }
        });
    let content = keyboard::keyboard_control_with_temporary_disable(
        state.id(key),
        action,
        state
            .active
            .is_some_and(|pending| pending.kind == JobKind::Refresh),
        content,
    );
    semantics::control(
        owner,
        iced::advanced::widget::Id::from(state.id(key)),
        label,
        metadata,
        target.map(semantics::Target::Tunnels),
        content,
    )
}

fn remote_details_identity(remote: &RemoteTunnel) -> (&str, &str, &str) {
    (&remote.account_id, &remote.device_id, &remote.service_id)
}

fn remote_details_key(remote: &RemoteTunnel) -> String {
    let (account, device, service) = remote_details_identity(remote);
    format!("details:{account}:{device}:{service}")
}

fn named_service_action_labels(action: &str, full_name: &str) -> (String, String) {
    let full = format!("{action}: {full_name}");
    let name = full_name.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<_> = name.chars().collect();
    // Keep the focused action self-identifying without making a long service
    // name taller than the compact viewport. The heading and semantics stay full.
    let visible_name = if chars.len() > 40 {
        format!(
            "{}…{}",
            chars[..24].iter().collect::<String>(),
            chars[chars.len() - 15..].iter().collect::<String>()
        )
    } else {
        name
    };
    (full, format!("{action}: {visible_name}"))
}

fn transport_label(transport: TunnelTransport) -> &'static str {
    match transport {
        TunnelTransport::Tcp => "TCP",
        TunnelTransport::Udp => "UDP",
    }
}

fn identity_preview(value: &str) -> String {
    let chars: Vec<_> = value.chars().collect();
    if chars.len() <= 16 {
        value.to_owned()
    } else {
        format!(
            "{}…{}",
            chars[..8].iter().collect::<String>(),
            chars[chars.len() - 4..].iter().collect::<String>()
        )
    }
}

fn grouped_id(value: &str) -> String {
    value
        .chars()
        .collect::<Vec<_>>()
        .chunks(8)
        .map(|part| part.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Synthetic CPU widget states. These never own a Provider or an Engine.
/// Engine-dependent action admission is unchanged. Harnesses inspect local
/// widget messages without dispatching actions such as Retry, which retain
/// their normal side effects. These fixtures do not qualify transport or native UI.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum RenderFixture {
    Empty,
    Loading,
    Error,
    Draft,
}

#[cfg(test)]
pub(crate) fn render_fixture(fixture: RenderFixture) -> State {
    let context = Context {
        account_id: "0".repeat(64),
        generation: 1,
        endpoint: centeral_sdk::Endpoint {
            port: 1,
            token: "render-fixture-no-provider".into(),
        },
        config_dir: std::path::PathBuf::new(),
    };
    let mut state = State {
        desired: Some(context.clone()),
        current: Some(context.clone()),
        epoch: 1,
        presentation_override: Some(PresentationAvailability {
            connected: true,
            accepts_actions: true,
            ready: true,
            editable: true,
        }),
        ..State::default()
    };
    match fixture {
        RenderFixture::Empty => {}
        RenderFixture::Loading => {
            state.presentation_override = None;
            state.sequence = 1;
            state.active = Some(Pending {
                request: 1,
                kind: JobKind::Open,
            });
        }
        RenderFixture::Error => {
            state.presentation_override = None;
            state.needs_retry = true;
            state.error = Some("Centeral could not be reached. Try connecting again.".into());
        }
        RenderFixture::Draft => {
            state.draft_open = true;
            state.draft_account = Some(context.account_id);
            state.draft.name = "Development server".into();
            state.draft.port = "8080".into();
        }
    }
    state
}

/// A retained real Engine for the outer management-retry projection test only.
#[cfg(test)]
pub(crate) async fn with_cleanup_test_state<F, Fut>(exercise: F)
where
    F: FnOnce(State) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    super::tunnels_core::provider_regressions::with_validation_engine(
        |context, engine| async move {
            exercise(State {
                current: Some(context),
                desired: None,
                engine: Some(engine),
                error: Some("Owned listener cleanup pending".into()),
                shutdown_error: Some("Owned listener cleanup pending".into()),
                needs_retry: true,
                ..State::default()
            })
            .await;
        },
    )
    .await;
}

#[cfg(test)]
pub(crate) fn render_fixture_closed_forward() -> State {
    let mut state = render_fixture(RenderFixture::Empty);
    state.snapshot.forwards.push(super::tunnels_core::Forward {
        transport: TunnelTransport::Tcp,
        id: "fixture-closed-forward".into(),
        host: "127.0.0.1".into(),
        port: 34897,
        display_name: "Closed test service".into(),
        status: "Closed at both ends".into(),
        recorded_error: None,
        address_available: false,
        can_retry: false,
    });
    state
}

#[cfg(test)]
pub(crate) fn render_fixture_listening_forward() -> State {
    let mut state = render_fixture_closed_forward();
    let forward = &mut state.snapshot.forwards[0];
    forward.status = "Listening · 0 active · 1 accepted · 0 pending cleanup".into();
    forward.address_available = true;
    state
}

/// Project the saved loopback listener receipt without an Engine or Provider.
#[cfg(test)]
pub(crate) fn render_fixture_forward_public_feedback(
    state: &mut State,
    accepted_connections: u64,
    last_error: Option<&str>,
) {
    state.snapshot.forwards = vec![
        super::tunnels_core::Forward::render_fixture_tcp_public_feedback(
            accepted_connections,
            last_error,
        ),
    ];
}

/// Synthetic catalog for ordinary multi-service density and keyboard traversal.
/// As with the listening-forward fixture, no Engine or listener is constructed.
#[cfg(test)]
pub(crate) fn render_fixture_populated_catalog() -> (State, Vec<RemoteTunnel>) {
    let mut state = render_fixture_listening_forward();
    state.snapshot.forwards[0].display_name = "Archive local port".into();
    state.snapshot.owned = vec![
        super::tunnels_core::OwnedTunnel {
            service_id: "1".repeat(64),
            name: "Web preview".into(),
            host: "127.0.0.1".into(),
            port: 8080,
            transport: TunnelTransport::Tcp,
            group_id: None,
            active: true,
            cleanup_error: None,
        },
        super::tunnels_core::OwnedTunnel {
            service_id: "2".repeat(64),
            name: "Local DNS".into(),
            host: "127.0.0.1".into(),
            port: 5353,
            transport: TunnelTransport::Udp,
            group_id: None,
            active: true,
            cleanup_error: None,
        },
    ];
    state.snapshot.remote = [
        ("3", "Photo archive", TunnelTransport::Tcp),
        ("4", "Development shell", TunnelTransport::Tcp),
        ("5", "Lab DNS", TunnelTransport::Udp),
    ]
    .into_iter()
    .map(|(id, name, transport)| RemoteTunnel {
        account_id: "a".repeat(64),
        device_id: id.repeat(64),
        service_id: id.repeat(64),
        tunnel_id: format!("catalog-{id}"),
        display_name: name.into(),
        transport,
    })
    .collect();
    let expected = state.snapshot.remote.clone();
    (state, expected)
}

#[cfg(test)]
pub(crate) fn render_fixture_long_named_catalog() -> (State, Vec<RemoteTunnel>) {
    let (mut state, _) = render_fixture_populated_catalog();
    for remote in &mut state.snapshot.remote {
        remote.display_name = format!("{} {} archive", remote.display_name, "W".repeat(160));
    }
    let expected = state.snapshot.remote.clone();
    (state, expected)
}

#[cfg(test)]
pub(crate) fn render_fixture_owned_card_states(
    name: &str,
    host: &str,
    group_name: &str,
    cleanup_error: Option<&str>,
    confirming: bool,
) -> State {
    let (mut state, _) = render_fixture_populated_catalog();
    let group_id = "fixture-owned-layout-group".to_owned();
    state.snapshot.groups = vec![centeral_sdk::protocol::GroupRecord {
        id: group_id.clone(),
        name: group_name.to_owned(),
        members: Vec::new(),
        resources: Vec::new(),
        created_at: 42,
    }];
    let service = &mut state.snapshot.owned[0];
    service.name = name.to_owned();
    service.host = host.to_owned();
    service.group_id = Some(group_id);
    service.cleanup_error = cleanup_error.map(str::to_owned);
    state.remove_confirmation = confirming.then(|| service.service_id.clone());
    state.snapshot.owned[1].active = false;
    // Seed presentation state only. Engine-dependent admission remains false;
    // even the real confirmation/cancel widget messages cannot remove a service.
    state
}

#[cfg(test)]
pub(crate) fn render_fixture_set_refresh(state: &mut State, pending: bool) -> Task<Message> {
    let was_refreshing = refreshing(state);
    state.active = pending.then_some(Pending {
        request: 1,
        kind: JobKind::Refresh,
    });
    state.presentation_override.as_mut().unwrap().ready = !pending;
    // Exercise the same scoped UI work as the production pending transition.
    reveal_after_refresh_transition(state, was_refreshing)
}

/// Exercise only the synchronous validation branch; operational admission stays disabled.
#[cfg(test)]
pub(crate) fn render_fixture_invalid_port(state: &mut State) {
    assert!(state.engine.is_none() && state.active.is_none() && state.draft_open);
    state.draft.port = "0".into();
    state.draft.transport = TunnelTransport::Udp;
}

#[cfg(test)]
pub(crate) fn render_fixture_reject_publish(state: &mut State) -> Task<Message> {
    assert!(state.engine.is_none() && state.active.is_none() && state.draft_open);
    assert!(validated_publish(state).is_err());
    publish_draft(state)
}

/// Exercise the same local cancellation/reveal branch without acquiring an Engine.
#[cfg(test)]
pub(crate) fn render_fixture_cancel_draft(state: &mut State) -> Task<Message> {
    assert!(state.engine.is_none() && state.active.is_none() && state.draft_open);
    let before = semantic_adapter::admission_state(state);
    let task = cancel_draft(state);
    semantic_adapter::invalidate_if_changed(state, before);
    task
}

#[cfg(test)]
pub(crate) fn render_fixture_draft_values(
    state: &State,
) -> (String, String, String, TunnelTransport, Option<String>) {
    (
        state.draft.name.clone(),
        state.draft.host.clone(),
        state.draft.port.clone(),
        state.draft.transport,
        state.draft.group_id.clone(),
    )
}

/// Change only feedback so render tests can retain the same input widget tree.
#[cfg(test)]
pub(crate) fn render_fixture_set_error(state: &mut State, error: Option<String>) {
    state.error = error;
}

#[cfg(test)]
pub(crate) fn error_semantic_fixture() -> (State, SemanticTarget) {
    let state = State {
        error: Some("Owned presentation error".into()),
        ..State::default()
    };
    let target = semantic_adapter::control_target(&state, &state.action(Command::DismissError))
        .expect("ordinary enabled error dismissal target");
    (state, target)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn context(account: &str, generation: u64) -> Context {
        Context {
            account_id: account.into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "test-only".into(),
            },
            config_dir: "/private/features".into(),
        }
    }

    #[tokio::test]
    async fn exhausted_request_ids_drain_then_run_shutdown_and_fence_retry_receipts() {
        use centeral_sdk::protocol::{
            AppRecord, ConnectionPolicy, DeviceRecord, Request, Response,
        };
        use futures::{FutureExt, StreamExt};
        use std::{
            panic::AssertUnwindSafe,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
        };

        // Only identity/admission IPC is scripted. Both close tasks below execute
        // the actual retained Engine::shutdown; no fixture calls it out of band.
        struct IdentityProvider {
            fail: Arc<AtomicBool>,
            reads: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for IdentityProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                assert_eq!(app_id, super::super::tunnels_core::APP_ID);
                match request {
                    Request::Ping => Response::Pong,
                    Request::GetIdentity => {
                        self.reads.fetch_add(1, Ordering::SeqCst);
                        if self.fail.swap(false, Ordering::SeqCst) {
                            Response::Error {
                                code: "fixture".into(),
                                message: "Injected identity read failure".into(),
                            }
                        } else {
                            Response::Identity {
                                public_key: "a".repeat(64),
                                connection_policy: ConnectionPolicy::Open,
                            }
                        }
                    }
                    Request::ListDevices => Response::Devices(vec![DeviceRecord {
                        id: "d".repeat(64),
                        name: "Owned fixture".into(),
                        platform: "test".into(),
                        added_at: 1,
                        last_seen_at: 1,
                        current: true,
                        revoked: false,
                    }]),
                    Request::RegisterApp(app) => Response::App(AppRecord {
                        id: app_id.into(),
                        display_name: app.display_name,
                        protocols: app.protocols,
                    }),
                    _ => Response::Error {
                        code: "fixture".into(),
                        message: "Unexpected request".into(),
                    },
                }
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let endpoint_path = directory.path().join("provider.json");
        let fail = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let server = centeral_sdk::Server::bind(
            &endpoint_path,
            IdentityProvider {
                fail: fail.clone(),
                reads: reads.clone(),
            },
        )
        .await
        .unwrap();
        let context = Context {
            account_id: "a".repeat(64),
            generation: 1,
            endpoint: serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap(),
            config_dir: directory.path().join("config"),
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut worker = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let outcome = tokio::time::timeout(
            Duration::from_secs(15),
            AssertUnwindSafe(async {
                let engine = Engine::connect(context.clone()).await.unwrap();
                let mut state = State {
                    desired: Some(context.clone()),
                    current: Some(context),
                    engine: Some(engine),
                    sequence: u64::MAX,
                    active: Some(Pending {
                        request: 17,
                        kind: JobKind::Connect,
                    }),
                    ..State::default()
                };
                assert_eq!(state.begin(JobKind::Connect), None);
                assert_eq!(state.active.unwrap().request, 17);
                assert_eq!(set_context(&mut state, None).units(), 0);
                assert!(state.close_attempt.is_none());
                assert!(!is_quiescent(&state));
                let before = reads.load(Ordering::SeqCst);
                fail.store(true, Ordering::SeqCst);
                let close = update(
                    &mut state,
                    Message::Completed {
                        request: 17,
                        snapshot: None,
                        error: None,
                    },
                );
                let first = state.close_attempt.clone().unwrap();
                let mut outputs =
                    iced_runtime::task::into_stream(close).expect("ordinary owned close");
                let iced_runtime::Action::Output(old @ Message::Closed { result: Err(_), .. }) =
                    tokio::time::timeout(Duration::from_secs(5), outputs.next())
                        .await
                        .unwrap()
                        .unwrap()
                else {
                    panic!("actual shutdown must report the injected Provider failure");
                };
                assert!(outputs.next().await.is_none());
                assert_eq!(reads.load(Ordering::SeqCst), before + 1);
                assert_eq!(update(&mut state, old.clone()).units(), 0);
                assert!(state.engine.is_some() && !is_quiescent(&state));
                assert!(
                    shutdown_error(&state)
                        .unwrap()
                        .contains("Injected identity read failure")
                );
                let retry = retry_shutdown(&mut state);
                let second = state.close_attempt.clone().unwrap();
                assert!(!first.same(&second));
                assert_eq!(update(&mut state, old).units(), 0);
                assert_eq!(
                    update(
                        &mut state,
                        Message::Completed {
                            request: u64::MAX,
                            snapshot: None,
                            error: None,
                        }
                    )
                    .units(),
                    0
                );
                // A success bearing the old allocation must not release the engine either.
                assert_eq!(
                    update(
                        &mut state,
                        Message::Closed {
                            request: u64::MAX,
                            attempt: first,
                            result: Ok(()),
                        }
                    )
                    .units(),
                    0
                );
                assert!(
                    state
                        .close_attempt
                        .as_ref()
                        .is_some_and(|owned| owned.same(&second))
                );
                assert_eq!(state.active.unwrap().request, u64::MAX);
                assert_eq!(state.active.unwrap().kind, JobKind::Shutdown);
                assert!(state.engine.is_some() && !is_quiescent(&state));
                let mut outputs =
                    iced_runtime::task::into_stream(retry).expect("ordinary owned retry");
                let iced_runtime::Action::Output(message @ Message::Closed { result: Ok(()), .. }) =
                    tokio::time::timeout(Duration::from_secs(5), outputs.next())
                        .await
                        .unwrap()
                        .unwrap()
                else {
                    panic!("retry must finish actual shutdown on the same engine");
                };
                assert_eq!(reads.load(Ordering::SeqCst), before + 2);
                assert_eq!(update(&mut state, message).units(), 0);
                assert!(outputs.next().await.is_none());
                assert!(state.engine.is_none() && is_quiescent(&state));
                assert!(state.close_attempt.is_none() && shutdown_error(&state).is_none());
                assert_eq!(state.sequence, u64::MAX);
            })
            .catch_unwind(),
        )
        .await;
        let _ = stop.send(());
        let closure = tokio::time::timeout(Duration::from_secs(5), &mut worker).await;
        if closure.is_err() {
            worker.abort();
            let _ = worker.await;
        }
        assert!(
            matches!(closure, Ok(Ok(Ok(())))),
            "owned Provider fixture must join"
        );
        match outcome.expect("bounded controller shutdown") {
            Ok(()) => {}
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[test]
    fn exhausted_semantic_revision_rejects_old_targets_without_discarding_draft() {
        let mut state = render_fixture(RenderFixture::Draft);
        state.semantic_revision = u64::MAX;
        state.error = Some("Previous validation".into());
        let action = state.action(Command::DismissError);
        let target = semantic_adapter::control_target(&state, &action).unwrap();
        assert!(resolve_semantic(&state, target.clone()).is_some());
        let before = semantic_adapter::admission_state(&state);
        state.error = Some("Current validation".into());
        semantic_adapter::invalidate_if_changed(&mut state, before);
        assert!(state.identity_exhausted);
        assert!(resolve_semantic(&state, target).is_none());
        let _ = update(&mut state, action);
        assert_eq!(state.error.as_deref(), Some("Current validation"));
        assert!(state.draft_open);
        assert!(semantic_adapter::semantic_field_target(&state, SemanticFieldId::Name).is_none());
    }

    #[test]
    fn shared_services_target_skips_ambiguous_keys_in_snapshot_order() {
        let (mut state, rows) = render_fixture_populated_catalog();
        assert_eq!(state.shared_services_target(), Some(&rows[0]));
        let mut collision = rows[0].clone();
        collision.tunnel_id.push_str("-replacement");
        state.snapshot.remote.push(collision);
        assert_eq!(state.shared_services_target(), Some(&rows[1]));
        assert!(!state.can_view_shared_services(&rows[0]));
        assert!(state.can_view_shared_services(&rows[1]));
        state.snapshot.remote.swap(1, 2);
        assert_eq!(state.shared_services_target(), Some(&rows[2]));
        state.desired = Some(context("different account", 2));
        assert!(state.shared_services_target().is_none());
        assert!(!state.can_view_shared_services(&rows[2]));
        state.desired = state.current.clone();
        state
            .snapshot
            .remote
            .retain(|row| row.service_id == rows[0].service_id);
        assert!(state.shared_services_target().is_none());
    }

    #[test]
    fn render_fixture_presentation_does_not_admit_engine_actions() {
        for fixture in [RenderFixture::Empty, RenderFixture::Draft] {
            let mut state = render_fixture(fixture);
            assert!(state.presentation_availability().ready);
            assert!(state.presentation_availability().editable);
            assert!(state.engine.is_none());
            assert!(!state.accepts_actions() && !state.ready() && !state.editable());
            let original = state.draft.clone();
            let message = state.action(Command::Name("must not change".into()));
            let _ = update(&mut state, message);
            assert_eq!(state.draft, original);
            assert!(state.active.is_none());
        }
    }

    #[test]
    fn stale_ui_action_cannot_change_new_account_draft() {
        let mut state = State {
            epoch: 2,
            draft_open: true,
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Action {
                epoch: 1,
                command: Command::Name("old account".into()),
            },
        );
        assert!(state.draft.name.is_empty());
    }

    #[test]
    fn context_switch_does_not_replace_an_inflight_owner() {
        let old = context("old", 1);
        let new = context("new", 2);
        let mut state = State {
            desired: Some(old.clone()),
            current: Some(old),
            epoch: 1,
            active: Some(Pending {
                request: 9,
                kind: JobKind::Publish,
            }),
            ..State::default()
        };
        let _ = set_context(&mut state, Some(new.clone()));
        assert_eq!(state.desired, Some(new));
        assert_eq!(state.active.unwrap().request, 9);
        assert!(!is_quiescent(&state));
        assert!(!state.ready());
    }

    #[test]
    fn stale_completion_does_not_release_current_operation() {
        let mut state = State {
            active: Some(Pending {
                request: 12,
                kind: JobKind::Remove,
            }),
            error: Some("current failure".into()),
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Completed {
                request: 11,
                snapshot: Some(Snapshot::default()),
                error: None,
            },
        );
        assert_eq!(state.active.unwrap().request, 12);
        assert_eq!(state.error.as_deref(), Some("current failure"));
        assert!(
            state.notice.is_none(),
            "stale completion cannot announce an opened port"
        );
        state.active.as_mut().unwrap().kind = JobKind::Connect;
        let _ = update(
            &mut state,
            Message::Completed {
                request: 12,
                snapshot: Some(Snapshot::default()),
                error: None,
            },
        );
        assert!(state.active.is_none() && state.error.is_none());
        assert_eq!(
            state.notice.as_deref(),
            Some("Local port opened. Connect your clients to the address below.")
        );
    }

    #[test]
    fn publish_requires_valid_port_and_a_current_selected_group() {
        let mut state = State::default();
        state.draft.name = "App".into();
        for port in ["0", "65536", "-1", "abc", ""] {
            state.draft.port = port.into();
            assert!(validated_publish(&state).is_err());
        }
        state.draft.port = "443".into();
        assert!(validated_publish(&state).is_ok());
        state.draft.group_id = Some("removed".into());
        assert!(validated_publish(&state).is_err());
    }

    #[test]
    fn service_name_obeys_both_character_and_utf8_byte_limits() {
        let mut state = State::default();
        state.draft.port = "443".into();
        state.draft.name = "a".repeat(240);
        assert!(validated_publish(&state).is_ok());
        state.draft.name.push('a');
        assert!(validated_publish(&state).is_err());
        state.draft.name = "\u{e9}".repeat(128);
        assert_eq!(state.draft.name.len(), 256);
        assert!(validated_publish(&state).is_ok());
        state.draft.name.push('\u{e9}');
        assert!(validated_publish(&state).is_err());
    }

    #[test]
    fn stopped_context_is_quiescent_only_without_an_owned_job() {
        let mut state = State::default();
        assert!(is_quiescent(&state));
        state.active = Some(Pending {
            request: 1,
            kind: JobKind::Shutdown,
        });
        assert!(!is_quiescent(&state));
    }

    #[test]
    fn failed_publication_exposes_ownership_before_allowing_another() {
        let mut state = State {
            draft_open: true,
            active: Some(Pending {
                request: 2,
                kind: JobKind::Publish,
            }),
            ..State::default()
        };
        state.draft.name = "Keep this draft".into();
        let _ = update(
            &mut state,
            Message::Completed {
                request: 2,
                snapshot: None,
                error: Some("Publication cleanup pending".into()),
            },
        );
        assert!(!state.draft_open);
        assert!(state.retained_draft);
        assert!(state.publication_blocked());
        assert_eq!(state.draft.name, "Keep this draft");
    }

    #[test]
    fn closed_listener_does_not_offer_an_active_address() {
        let mut state = render_fixture_closed_forward();
        let message = state.action(Command::CopyAddress {
            id: "fixture-closed-forward".into(),
            address: "127.0.0.1:34897".into(),
        });
        assert!(!state.snapshot.forwards[0].address_available);
        assert_eq!(update(&mut state, message).units(), 0);
    }

    #[tokio::test]
    async fn failed_listener_shutdown_retains_engine_and_exposes_retry_without_rebinding() {
        super::super::tunnels_core::provider_regressions::with_validation_engine(
            |context, engine| async move {
                let attempt = CloseAttempt::new();
                let mut state = State {
                    current: Some(context.clone()),
                    desired: None,
                    engine: Some(engine),
                    active: Some(Pending {
                        request: 8,
                        kind: JobKind::Shutdown,
                    }),
                    close_attempt: Some(attempt.clone()),
                    ..State::default()
                };
                let _ = update(
                    &mut state,
                    Message::Closed {
                        request: 8,
                        attempt,
                        result: Err("remote cleanup pending".into()),
                    },
                );
                assert!(state.engine.is_some());
                assert_eq!(state.current, Some(context));
                assert!(!is_quiescent(&state));
                let retry = retry_shutdown(&mut state);
                assert_eq!(retry.units(), 1);
                assert!(
                    state
                        .active
                        .is_some_and(|pending| pending.kind == JobKind::Shutdown)
                );
                assert!(state.engine.is_some());
                // Task is intentionally not driven: no extra Provider action in this
                // reducer test. Actual API cleanup is covered by the core fixture.
                drop(retry);
            },
        )
        .await;
    }

    #[test]
    fn stopped_retry_does_not_erase_unfinished_cleanup() {
        let attempt = CloseAttempt::new();
        let mut state = State {
            active: Some(Pending {
                request: 3,
                kind: JobKind::Shutdown,
            }),
            close_attempt: Some(attempt.clone()),
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Closed {
                request: 3,
                attempt,
                result: Err("Provider stopped".into()),
            },
        );
        assert!(is_quiescent(&state));
        let retained = shutdown_error(&state).unwrap().to_owned();
        let _ = update(
            &mut state,
            Message::Action {
                epoch: 0,
                command: Command::Retry,
            },
        );
        assert_eq!(shutdown_error(&state), Some(retained.as_str()));
        assert_eq!(state.error.as_deref(), Some(retained.as_str()));
        assert!(state.needs_retry);
    }

    #[test]
    fn background_refresh_preserves_the_last_operation_error() {
        let mut state = State {
            active: Some(Pending {
                request: 4,
                kind: JobKind::Refresh,
            }),
            error: Some("Removal needs attention".into()),
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Completed {
                request: 4,
                snapshot: Some(Snapshot::default()),
                error: None,
            },
        );
        assert_eq!(state.error.as_deref(), Some("Removal needs attention"));
    }

    fn drafting_state() -> State {
        let context = context("draft-account", 1);
        State {
            desired: Some(context.clone()),
            current: Some(context),
            draft_open: true,
            draft: Draft {
                name: "Unsaved service".into(),
                host: "localhost".into(),
                port: "8080".into(),
                transport: TunnelTransport::Udp,
                group_id: Some("chosen-group".into()),
            },
            ..State::default()
        }
    }

    #[test]
    fn provider_restart_preserves_same_account_unsaved_form() {
        let mut state = drafting_state();
        let draft = state.draft.clone();
        let old_epoch = state.epoch;
        let _ = suspend_context(&mut state);
        assert!(state.desired.is_none());
        assert_eq!(state.draft_account.as_deref(), Some("draft-account"));
        assert_eq!(state.draft, draft);
        let _ = suspend_context(&mut state);
        let mut replacement = context("draft-account", 2);
        replacement.endpoint.token = "replacement-provider".into();
        let _ = set_context(&mut state, Some(replacement));
        assert!(state.draft_open);
        assert_eq!(state.draft, draft);
        let _ = update(
            &mut state,
            Message::Action {
                epoch: old_epoch,
                command: Command::CancelDraft,
            },
        );
        assert_eq!(state.draft, draft);
        assert!(state.draft_open);
    }

    #[test]
    fn provider_restart_preserves_a_failed_publication_draft() {
        let mut state = drafting_state();
        state.draft_open = false;
        state.retained_draft = true;
        state.draft.port = "invalid edited port".into();
        let draft = state.draft.clone();
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context("draft-account", 2)));
        assert_eq!(state.draft, draft);
        assert!(state.retained_draft);
        assert!(!state.draft_open);
    }

    #[test]
    fn explicit_logout_clears_an_already_suspended_draft() {
        let mut state = drafting_state();
        let _ = suspend_context(&mut state);
        assert!(state.desired.is_none());
        let _ = set_context(&mut state, None);
        assert_eq!(state.draft, Draft::default());
        assert!(state.draft_account.is_none());
        assert!(!state.draft_open && !state.retained_draft);
        let _ = set_context(&mut state, Some(context("draft-account", 3)));
        assert_eq!(state.draft, Draft::default());
    }

    #[test]
    fn a_different_account_cannot_restore_a_suspended_draft() {
        let mut state = drafting_state();
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context("different-account", 2)));
        assert_eq!(state.draft, Draft::default());
        assert!(state.draft_account.is_none());
        assert!(!state.draft_open && !state.retained_draft);
    }

    #[test]
    fn admitted_publish_completion_controls_the_preserved_draft_without_replay() {
        for resume_before_completion in [false, true] {
            for succeeded in [false, true] {
                let mut state = drafting_state();
                let original = state.draft.clone();
                state.sequence = 9;
                state.active = Some(Pending {
                    request: 9,
                    kind: JobKind::Publish,
                });
                let _ = suspend_context(&mut state);
                if resume_before_completion {
                    let _ = set_context(&mut state, Some(context("draft-account", 2)));
                }
                assert_eq!(state.active.unwrap().request, 9);
                assert_eq!(state.active.unwrap().kind, JobKind::Publish);
                let _ = update(
                    &mut state,
                    Message::Completed {
                        request: 9,
                        snapshot: Some(Snapshot::default()),
                        error: (!succeeded).then(|| "Publication failed".into()),
                    },
                );
                assert!(
                    state
                        .active
                        .is_none_or(|pending| pending.kind == JobKind::Open)
                );
                if succeeded {
                    assert_eq!(state.draft, Draft::default());
                    assert!(!state.draft_open && !state.retained_draft);
                    assert!(state.draft_account.is_none());
                } else {
                    assert_eq!(state.draft, original);
                    assert!(state.retained_draft && !state.draft_open);
                    assert_eq!(state.draft_account.as_deref(), Some("draft-account"));
                }
            }
        }
    }

    #[test]
    fn publish_failure_after_explicit_logout_does_not_resurrect_the_form() {
        let mut state = drafting_state();
        state.active = Some(Pending {
            request: 10,
            kind: JobKind::Publish,
        });
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, None);
        let _ = update(
            &mut state,
            Message::Completed {
                request: 10,
                snapshot: None,
                error: Some("Publication failed".into()),
            },
        );
        assert_eq!(state.draft, Draft::default());
        assert!(state.draft_account.is_none());
        assert!(!state.draft_open && !state.retained_draft);
    }
}
