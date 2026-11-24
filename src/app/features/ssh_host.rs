//! Explicit local shell publication, sharing the standalone service directory.
#![forbid(unsafe_code)]

use super::super::super::{
    elevated_surface_style, keyboard, subtle_button_style, surface_style, text_input_style,
};
use super::super::Context;
use crate::app::semantics::{self, Accessibility};
use centeral_sdk::protocol::GroupRecord;
use centeral_sdk::terminal_stream::PROTOCOL;
use centeralssh_core::{ServiceConfig, ServiceOwner, SshEngine, validate_service_name};
use centeralssh_host::{CleanupStatus, Host, HostConfig};
use futures::{SinkExt, StreamExt};
use iced::widget::{button, checkbox, column, container, row, scrollable, text, text_input};
use iced::{Element, Length, Subscription, Task};
use iced_winit::accessibility::{GroupRole, TextRole};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, watch};
#[path = "ssh_host_semantics.rs"]
mod semantic_adapter;
pub use semantic_adapter::{
    SemanticFieldTarget, SemanticTarget, resolve_semantic, semantic_field_enabled,
    semantic_field_resolve, semantic_field_value, semantic_revision,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directory {
    owner: ServiceOwner,
    services: Vec<ServiceConfig>,
    groups: Vec<GroupRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    id: String,
    name: String,
    group_ids: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub enum Intent {
    Existing(ServiceConfig),
    New {
        id: String,
        name: String,
        group_ids: Vec<String>,
    },
}

impl Intent {
    fn id(&self) -> &str {
        match self {
            Self::Existing(service) => &service.id,
            Self::New { id, .. } => id,
        }
    }

    fn terminal(&self) -> Result<bool, String> {
        match self {
            Self::New { .. } => Ok(true),
            Self::Existing(service) => match service.terminal_protocol.as_deref() {
                Some(PROTOCOL) => Ok(true),
                None => Ok(false),
                Some(_) => Err("This saved shell uses an unsupported terminal protocol".into()),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Confirmation {
    Remove(ServiceConfig, ServiceOwner),
    BindOwner(ServiceConfig, ServiceOwner),
}

#[derive(Clone, Debug)]
struct Pending {
    serial: u64,
    context: Context,
    creation: Option<Draft>,
}

struct SuspendedDraft {
    origin: Context,
    pending_origin: Option<Context>,
    draft: Option<Draft>,
}

#[derive(Default)]
pub struct State {
    semantic_revision: u64,
    context: Option<Context>,
    sequence: u64,
    pending: Option<Pending>,
    refresh_needed: bool,
    directory: Option<Directory>,
    directory_error: Option<String>,
    draft: Option<Draft>,
    suspended: Option<SuspendedDraft>,
    resumed_origin: Option<Context>,
    retiring_context: Option<Context>,
    retired_cleanup: Vec<(Context, String)>,
    confirmation: Option<Confirmation>,
    active: Option<Arc<Runtime>>,
    closing: BTreeMap<u64, (u64, Arc<Runtime>)>,
    failed_cleanup: BTreeMap<u64, CleanupFailure>,
    error: Option<String>,
    status: Option<String>,
    #[cfg(test)]
    render_running: bool,
}

#[derive(Clone, Debug)]
pub enum Message {
    Refresh(Context),
    NewShell(Context),
    NameChanged(Context, String, String),
    ToggleGroup(Context, String, String, bool),
    CancelDraft(Context, String),
    CreateAndStart(Context, Draft),
    Start(Context, ServiceConfig, ServiceOwner),
    Stop(u64),
    RequestConfirmation(Context, Confirmation),
    CancelConfirmation(Context, Confirmation),
    Confirm(Context, Confirmation),
    RetryCleanup(Vec<(u64, u64)>),
    DismissError(String),
    Loaded(u64, Context, Result<Directory, String>),
    Started(u64, Context, StartOutcome),
    Mutated(u64, Context, Result<(), String>),
    Stopped(u64, u64, StopReport),
    HostEnded(u64, Result<(), String>),
    HostCleanup(u64, CleanupStatus),
}

struct CleanupFailure {
    attempt: u64,
    runtime: Arc<Runtime>,
    error: String,
}

#[derive(Clone, Debug)]
pub struct StartOutcome {
    runtime: Option<Arc<Runtime>>,
    service: Result<ServiceConfig, String>,
    cleanup_notices: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct StopReport {
    publication_error: Option<String>,
    host_error: Option<String>,
    host_joined: bool,
}

impl StopReport {
    fn error(&self) -> Option<String> {
        match (&self.publication_error, &self.host_error) {
            (None, None) => None,
            (Some(error), None) => Some(format!("Shell publication cleanup: {error}")),
            (None, Some(error)) => Some(format!("Local shell cleanup: {error}")),
            (Some(publication), Some(host)) => Some(format!(
                "Shell publication cleanup: {publication}; local shell cleanup: {host}"
            )),
        }
    }
}

pub struct Runtime {
    serial: u64,
    context: Context,
    service_id: String,
    new_service: bool,
    creation_failed: AtomicBool,
    name: String,
    owner: ServiceOwner,
    engine: Mutex<SshEngine>,
    host: Mutex<Host>,
    host_joined: AtomicBool,
    publication_joined: AtomicBool,
    delivered: AtomicBool,
    completion: watch::Receiver<Option<Result<(), String>>>,
    cleanup: watch::Receiver<CleanupStatus>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalShellRuntime")
            .field("serial", &self.serial)
            .field("service_id", &self.service_id)
            .finish_non_exhaustive()
    }
}

impl Runtime {
    async fn stop_local(&self) -> (Result<(), String>, bool) {
        let mut host = self.host.lock().await;
        // Host retains its task and process owners through a parked failure or
        // cancellation. Only explicit Retry Cleanup calls this again.
        let result = host
            .shutdown_retained()
            .await
            .map_err(|error| error.to_string());
        let joined = host.is_joined();
        self.host_joined.store(joined, Ordering::Release);
        (result, joined)
    }

    async fn stop_publication(&self) -> Result<(), String> {
        // Keep this exact core operation owned through its post-retirement map
        // cleanup. An outer timeout would cancel before that epilogue and leave
        // a static File/socket lease behind. The SDK bounds each IPC request;
        // lock wait plus cleanup remains a live join, never a claimed timeout.
        let result = self
            .engine
            .lock()
            .await
            .stop_service_runtime(&self.service_id, &self.owner)
            .await
            .map_err(|error| error.to_string());
        self.publication_joined.store(true, Ordering::Release);
        result
    }

    async fn stop(&self) -> StopReport {
        // Closing admission/processes must not wait for a stalled IPC cleanup,
        // and a publication failure must never skip the local Host join.
        let (publication, host) = tokio::join!(self.stop_publication(), self.stop_local());
        StopReport {
            publication_error: publication.err(),
            host_error: host.0.err(),
            host_joined: host.1,
        }
    }
}

pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    let before = semantic_adapter::admission(state);
    let context_changed = state.context != context;
    let task = set_context_inner(state, context);
    semantic_adapter::finish_transition(state, before, context_changed);
    task
}

fn set_context_inner(state: &mut State, context: Option<Context>) -> Task<Message> {
    // Explicit logout is destructive to draft preservation even when the
    // feature was already suspended with context None for a restart.
    if context.is_none() {
        state.suspended = None;
        state.resumed_origin = None;
        state.draft = None;
    }
    if state.context == context {
        return Task::none();
    }
    if let Some(current) = &state.context {
        state.retiring_context = Some(current.clone());
    } else if let Some(next) = &context {
        // The shell admits a successor only after the exact old Provider has
        // retired. No local owner may be discarded merely because it is old.
        archive_joined_cleanup(state, next);
    }
    let preserved = state.suspended.take().filter(|suspended| {
        context
            .as_ref()
            .is_some_and(|next| next.account_id == suspended.origin.account_id)
    });
    state.context = context;
    state.refresh_needed = state.context.is_some();
    state.directory = None;
    state.directory_error = None;
    if let Some(preserved) = preserved {
        state.draft = preserved.draft;
        state.resumed_origin = state
            .pending
            .as_ref()
            .filter(|pending| {
                pending.context == preserved.origin
                    || preserved.pending_origin.as_ref() == Some(&pending.context)
            })
            .map(|pending| pending.context.clone());
    } else {
        state.draft = None;
        state.resumed_origin = None;
        state.error = None;
    }
    state.confirmation = None;
    state.status = None;
    let stop = state
        .active
        .take()
        .map_or_else(Task::none, |runtime| begin_stop(state, runtime));
    Task::batch([stop, maybe_refresh(state)])
}

/// Preserve an unsaved draft for an explicit same-account Provider restart.
/// Runtime admission stops immediately; all existing owners still close/join.
pub fn suspend_context(state: &mut State) -> Task<Message> {
    let before = semantic_adapter::admission(state);
    let task = suspend_context_inner(state);
    semantic_adapter::finish_transition(state, before, false);
    task
}

fn suspend_context_inner(state: &mut State) -> Task<Message> {
    let Some(origin) = state.context.take() else {
        return Task::none();
    };
    let pending_origin = state
        .pending
        .as_ref()
        .filter(|pending| pending.context.account_id == origin.account_id)
        .map(|pending| pending.context.clone());
    state.retiring_context = Some(origin.clone());
    state.suspended = Some(SuspendedDraft {
        origin,
        pending_origin,
        draft: state.draft.take(),
    });
    state.resumed_origin = None;
    state.refresh_needed = false;
    state.directory = None;
    state.directory_error = None;
    state.confirmation = None;
    state.status = None;
    state
        .active
        .take()
        .map_or_else(Task::none, |runtime| begin_stop(state, runtime))
}

pub fn is_quiescent(state: &State) -> bool {
    state.pending.is_none()
        && state.active.is_none()
        && state.closing.is_empty()
        && state.failed_cleanup.values().all(|failure| {
            failure.runtime.host_joined.load(Ordering::Acquire)
                && failure.runtime.publication_joined.load(Ordering::Acquire)
        })
}

pub fn shutdown_error(state: &State) -> Option<&str> {
    state
        .failed_cleanup
        .values()
        .next()
        .map(|failure| failure.error.as_str())
}

pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    let ids = cleanup_retry_ids(state);
    update(state, Message::RetryCleanup(ids))
}

pub fn active_name(state: &State) -> Option<&str> {
    #[cfg(test)]
    if state.active.is_none() && state.render_running {
        return Some("Rendered hosting shell");
    }
    state.active.as_ref().map(|runtime| runtime.name.as_str())
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    update_with_capability(state, message, Host::terminal_hosting_supported())
}

fn update_with_capability(
    state: &mut State,
    message: Message,
    terminal_supported: bool,
) -> Task<Message> {
    let before = semantic_adapter::admission(state);
    let task = update_with_capability_inner(state, message, terminal_supported);
    semantic_adapter::finish_transition(state, before, false);
    task
}

fn update_with_capability_inner(
    state: &mut State,
    message: Message,
    terminal_supported: bool,
) -> Task<Message> {
    let task = match message {
        Message::Refresh(context) if context_matches(state, &context) => {
            state.error = None;
            state.refresh_needed = true;
            Task::none()
        }
        Message::NewShell(context)
            if context_matches(state, &context)
                && can_mutate(state)
                && terminal_supported
                && state.draft.is_none()
                && state.confirmation.is_none() =>
        {
            state.draft = Some(Draft {
                id: SshEngine::new_service_id(),
                name: String::new(),
                group_ids: BTreeSet::new(),
            });
            state.error = None;
            Task::none()
        }
        Message::NameChanged(context, draft_id, name)
            if draft_matches(state, &context, &draft_id) && state.pending.is_none() =>
        {
            if let Some(draft) = &mut state.draft {
                draft.name = name;
            }
            Task::none()
        }
        Message::ToggleGroup(context, draft_id, id, checked)
            if draft_matches(state, &context, &draft_id) && state.pending.is_none() =>
        {
            if let Some(draft) = &mut state.draft {
                if checked {
                    draft.group_ids.insert(id);
                } else {
                    draft.group_ids.remove(&id);
                }
            }
            Task::none()
        }
        Message::CancelDraft(context, draft_id)
            if draft_matches(state, &context, &draft_id) && state.pending.is_none() =>
        {
            state.draft = None;
            state.error = None;
            Task::none()
        }
        Message::CreateAndStart(context, draft)
            if context_matches(state, &context)
                && can_mutate(state)
                && terminal_supported
                && state.draft.as_ref() == Some(&draft) =>
        {
            if let Err(error) = validate_service_name(&draft.name) {
                state.error = Some(error.to_string());
                return Task::none();
            }
            let Some(directory) = &state.directory else {
                return Task::none();
            };
            if draft
                .group_ids
                .iter()
                .any(|id| !directory.groups.iter().any(|group| group.id == *id))
            {
                state.error = Some("A selected group is no longer available. Review the selected groups before starting.".into());
                return Task::none();
            }
            let intent = Intent::New {
                id: draft.id.clone(),
                name: draft.name.clone(),
                group_ids: draft.group_ids.iter().cloned().collect(),
            };
            start(state, intent)
        }
        Message::Start(context, service, owner)
            if context_matches(state, &context)
                && can_mutate(state)
                && saved_matches(state, &service, &owner)
                && service_can_start(&service, terminal_supported) =>
        {
            start(state, Intent::Existing(service))
        }
        Message::Stop(serial)
            if state
                .active
                .as_ref()
                .is_some_and(|runtime| runtime.serial == serial) =>
        {
            state.active.take().map_or_else(Task::none, |runtime| {
                state.status = Some("Stopping this shell...".into());
                begin_stop(state, runtime)
            })
        }
        Message::RequestConfirmation(context, confirmation)
            if context_matches(state, &context)
                && can_mutate(state)
                && confirmation_matches_saved(state, &confirmation)
                && state.draft.is_none()
                && state.confirmation.is_none() =>
        {
            state.confirmation = Some(confirmation);
            Task::none()
        }
        Message::CancelConfirmation(context, confirmation)
            if context_matches(state, &context)
                && state.pending.is_none()
                && state.confirmation.as_ref() == Some(&confirmation) =>
        {
            state.confirmation = None;
            Task::none()
        }
        Message::Confirm(context, confirmation)
            if context_matches(state, &context)
                && can_mutate(state)
                && state.confirmation.as_ref() == Some(&confirmation)
                && confirmation_matches_saved(state, &confirmation) =>
        {
            let serial = next_operation(state, &context);
            let result_context = context.clone();
            Task::perform(
                async move { mutate(&context, confirmation).await },
                move |result| Message::Mutated(serial, result_context.clone(), result),
            )
        }
        Message::RetryCleanup(ids) => {
            let runtimes: Vec<_> = ids
                .into_iter()
                .filter_map(|(id, attempt)| {
                    if state
                        .failed_cleanup
                        .get(&id)
                        .is_some_and(|failure| failure.attempt == attempt)
                    {
                        state
                            .failed_cleanup
                            .remove(&id)
                            .map(|failure| failure.runtime)
                    } else {
                        None
                    }
                })
                .collect();
            Task::batch(
                runtimes
                    .into_iter()
                    .map(|runtime| begin_stop(state, runtime)),
            )
        }
        Message::DismissError(error) if state.error.as_ref() == Some(&error) => {
            state.error = None;
            Task::none()
        }
        Message::Loaded(serial, context, result) => {
            if finish_pending(state, serial, &context) && state.context.as_ref() == Some(&context) {
                match result {
                    Ok(directory) => {
                        state.directory = Some(directory);
                        state.directory_error = None;
                    }
                    Err(error) => {
                        state.directory_error = Some(error);
                    }
                }
            }
            Task::none()
        }
        Message::Started(serial, context, outcome) => {
            // iced messages are Clone. Delivery copies must not turn an already
            // adopted runtime into a stale cleanup, or retry a parked failure.
            if outcome
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.delivered.swap(true, Ordering::AcqRel))
            {
                return Task::none();
            }
            let captured = state
                .pending
                .as_ref()
                .filter(|pending| pending.serial == serial && pending.context == context)
                .cloned();
            let accepted = finish_pending(state, serial, &context);
            let current = accepted && state.context.as_ref() == Some(&context);
            let relevant = accepted && completion_is_relevant(state, &context);
            if let Some(captured) = captured.as_ref() {
                settle_created_draft(
                    state,
                    captured,
                    outcome.runtime.is_some() || outcome.service.is_ok(),
                );
            }
            if relevant && !current && !outcome.cleanup_notices.is_empty() {
                state.error = Some(format!(
                    "Shell startup settled during the Provider restart: {}",
                    outcome.cleanup_notices.join("; ")
                ));
            }
            if state.resumed_origin.as_ref() == Some(&context) {
                state.resumed_origin = None;
            }
            match (outcome.runtime, outcome.service) {
                (Some(runtime), Ok(service)) if current => {
                    let mut status = format!("{} is available to your devices", service.name);
                    if !outcome.cleanup_notices.is_empty() {
                        status.push_str(". ");
                        status.push_str(&outcome.cleanup_notices.join("; "));
                    }
                    state.status = Some(status);
                    state.draft = None;
                    state.active = Some(runtime);
                    state.refresh_needed = true;
                    Task::none()
                }
                (Some(runtime), result) => {
                    if runtime.new_service && result.is_err() {
                        // Cleanup success is not evidence that a new shell was saved.
                        // Retain this fact even if its error is dismissed or cleanup retried.
                        runtime.creation_failed.store(true, Ordering::Release);
                    }
                    if relevant && let Err(error) = result {
                        state.status = None;
                        if runtime.new_service {
                            // The save may have committed before publication
                            // failed. Never replay add/update over a row another
                            // app may now have edited under the same identity.
                            state.draft = None;
                            state.error = Some(format!(
                                "{error}. Saved settings may exist. Review the refreshed list before trying again."
                            ));
                        } else {
                            state.error = Some(error);
                        }
                    }
                    state.refresh_needed = state.context.is_some();
                    begin_stop(state, runtime)
                }
                (None, Err(error)) => {
                    if relevant {
                        state.status = None;
                        state.error = Some(error);
                    }
                    Task::none()
                }
                (None, Ok(_)) => {
                    if relevant {
                        state.status = None;
                        state.error =
                            Some("The shell start completed without a runtime owner".into());
                    }
                    Task::none()
                }
            }
        }
        Message::Mutated(serial, context, result) => {
            if finish_pending(state, serial, &context) && completion_is_relevant(state, &context) {
                match result {
                    Ok(()) => {
                        state.confirmation = None;
                        state.error = None;
                        state.status = None;
                    }
                    Err(error) => {
                        state.error = Some(error);
                        // A partial removal can retain a disabled row. Reopen
                        // confirmation from the refreshed exact row before retry.
                        state.confirmation = None;
                    }
                }
                state.refresh_needed = state.context.is_some();
            }
            if state.resumed_origin.as_ref() == Some(&context) {
                state.resumed_origin = None;
            }
            Task::none()
        }
        Message::Stopped(serial, attempt, report) => {
            if state
                .closing
                .get(&serial)
                .is_some_and(|(current, _)| *current == attempt)
                && let Some((_, runtime)) = state.closing.remove(&serial)
            {
                let current = state.context.as_ref() == Some(&runtime.context);
                if let Some(error) = report.error().or_else(|| {
                    (!report.host_joined || !runtime.publication_joined.load(Ordering::Acquire))
                        .then(|| {
                            "The local shell or publication still owns cleanup resources".to_owned()
                        })
                }) {
                    state.failed_cleanup.insert(
                        serial,
                        CleanupFailure {
                            attempt,
                            runtime,
                            error,
                        },
                    );
                } else if current {
                    state.status = Some(
                        if runtime.creation_failed.load(Ordering::Acquire) {
                            "Shell startup cleanup finished."
                        } else {
                            "Shell stopped. Its saved settings are retained."
                        }
                        .into(),
                    );
                }
                state.refresh_needed = state.context.is_some();
            }
            Task::none()
        }
        Message::HostEnded(serial, result) => {
            if state
                .active
                .as_ref()
                .is_some_and(|runtime| runtime.serial == serial)
            {
                let runtime = state.active.take().expect("matched local host");
                state.error = Some(
                    result
                        .err()
                        .unwrap_or_else(|| "The local shell host stopped unexpectedly".into()),
                );
                begin_stop(state, runtime)
            } else {
                Task::none()
            }
        }
        Message::HostCleanup(serial, status)
            if state
                .active
                .as_ref()
                .is_some_and(|runtime| runtime.serial == serial) =>
        {
            if status.pending() {
                let detail = status
                    .failures
                    .iter()
                    .find(|failure| failure.pending())
                    .map(|failure| failure.latest_error.as_str())
                    .or(status.unresolved_error.as_deref())
                    .unwrap_or("A shell session still owns cleanup resources");
                state.error = Some(format!(
                    "Shell cleanup needs attention: {detail}. Choose Stop shell to stop admission and retry cleanup."
                ));
            }
            Task::none()
        }
        _ => Task::none(),
    };
    Task::batch([task, maybe_refresh(state)])
}

fn can_mutate(state: &State) -> bool {
    state.context.is_some()
        && state.pending.is_none()
        && state.directory.is_some()
        && state.directory_error.is_none()
        && state.active.is_none()
        && state.closing.is_empty()
        && state.failed_cleanup.is_empty()
}

fn context_matches(state: &State, context: &Context) -> bool {
    state.context.as_ref() == Some(context)
}

fn completion_is_relevant(state: &State, context: &Context) -> bool {
    context_matches(state, context)
        || state.suspended.as_ref().is_some_and(|held| {
            &held.origin == context || held.pending_origin.as_ref() == Some(context)
        })
        || (state.resumed_origin.as_ref() == Some(context)
            && state
                .context
                .as_ref()
                .is_some_and(|current| current.account_id == context.account_id))
}

fn joined_predecessor(
    retired: &Context,
    successor: &Context,
    origin: &Context,
    host_joined: bool,
    publication_joined: bool,
) -> bool {
    retired != successor && retired == origin && host_joined && publication_joined
}

fn archive_joined_cleanup(state: &mut State, successor: &Context) -> bool {
    let Some(retired) = state.retiring_context.as_ref() else {
        return false;
    };
    if state.context.is_some()
        || !is_quiescent(state)
        || retired == successor
        || state.failed_cleanup.values().any(|failure| {
            !joined_predecessor(
                retired,
                successor,
                &failure.runtime.context,
                failure.runtime.host_joined.load(Ordering::Acquire),
                failure.runtime.publication_joined.load(Ordering::Acquire),
            )
        })
    {
        return false;
    }
    for failure in std::mem::take(&mut state.failed_cleanup).into_values() {
        state.retired_cleanup.push((failure.runtime.context.clone(), format!(
            "Previous Provider cleanup for shell {} reported: {}. Its local host and publication work have finished.",
            failure.runtime.service_id, failure.error,
        )));
    }
    state.retiring_context = None;
    true
}

fn settle_created_draft(state: &mut State, pending: &Pending, may_have_saved: bool) {
    let Some(creation) = pending.creation.as_ref().filter(|_| may_have_saved) else {
        return;
    };
    if state
        .context
        .as_ref()
        .is_some_and(|current| current.account_id == pending.context.account_id)
        && state
            .draft
            .as_ref()
            .is_some_and(|draft| draft.id == creation.id)
    {
        state.draft = None;
    }
    if let Some(held) = &mut state.suspended
        && held.origin.account_id == pending.context.account_id
        && held
            .draft
            .as_ref()
            .is_some_and(|draft| draft.id == creation.id)
    {
        held.draft = None;
    }
}

fn cleanup_retry_ids(state: &State) -> Vec<(u64, u64)> {
    state
        .failed_cleanup
        .iter()
        .map(|(id, failure)| (*id, failure.attempt))
        .collect()
}

fn draft_matches(state: &State, context: &Context, id: &str) -> bool {
    context_matches(state, context) && state.draft.as_ref().is_some_and(|draft| draft.id == id)
}

fn saved_matches(state: &State, expected: &ServiceConfig, owner: &ServiceOwner) -> bool {
    state.directory.as_ref().is_some_and(|directory| {
        &directory.owner == owner
            && directory
                .services
                .iter()
                .find(|service| service.id == expected.id)
                == Some(expected)
    })
}

fn service_can_start(service: &ServiceConfig, terminal_supported: bool) -> bool {
    service.enabled
        && match service.terminal_protocol.as_deref() {
            None => true,
            Some(PROTOCOL) => terminal_supported,
            Some(_) => false,
        }
}

fn hosting_notice(terminal_supported: bool) -> Option<&'static str> {
    (!terminal_supported).then_some(
        "Interactive shell hosting is unavailable on this platform or in this build. You can still connect to remote terminals or start saved command streams.",
    )
}

fn confirmation_matches_saved(state: &State, confirmation: &Confirmation) -> bool {
    match confirmation {
        Confirmation::Remove(service, owner) => {
            saved_matches(state, service, owner) && service.owner.as_ref() == Some(owner)
        }
        Confirmation::BindOwner(service, owner) => {
            saved_matches(state, service, owner) && service.owner.is_none()
        }
    }
}

fn next_operation(state: &mut State, context: &Context) -> u64 {
    state.sequence = state.sequence.wrapping_add(1);
    let serial = state.sequence;
    state.pending = Some(Pending {
        serial,
        context: context.clone(),
        creation: None,
    });
    serial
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

fn maybe_refresh(state: &mut State) -> Task<Message> {
    if !state.refresh_needed
        || state.pending.is_some()
        || !state.closing.is_empty()
        || !state.failed_cleanup.is_empty()
    {
        return Task::none();
    }
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    state.refresh_needed = false;
    let serial = next_operation(state, &context);
    let result_context = context.clone();
    Task::perform(
        async move { load_directory(&context).await },
        move |result| Message::Loaded(serial, result_context.clone(), result),
    )
}

fn start(state: &mut State, intent: Intent) -> Task<Message> {
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    let Some(owner) = state
        .directory
        .as_ref()
        .map(|directory| directory.owner.clone())
    else {
        return Task::none();
    };
    let serial = next_operation(state, &context);
    if let (
        Some(pending),
        Intent::New {
            id,
            name,
            group_ids,
        },
    ) = (&mut state.pending, &intent)
    {
        pending.creation = Some(Draft {
            id: id.clone(),
            name: name.clone(),
            group_ids: group_ids.iter().cloned().collect(),
        });
    }
    state.status = Some("Starting this shell...".into());
    state.error = None;
    let result_context = context.clone();
    Task::perform(
        async move { start_runtime(serial, &context, intent, owner).await },
        move |outcome| Message::Started(serial, result_context.clone(), outcome),
    )
}

fn begin_stop(state: &mut State, runtime: Arc<Runtime>) -> Task<Message> {
    let serial = runtime.serial;
    if state.closing.contains_key(&serial) {
        return Task::none();
    }
    state.sequence = state.sequence.wrapping_add(1);
    let attempt = state.sequence;
    state.closing.insert(serial, (attempt, runtime.clone()));
    Task::perform(async move { runtime.stop().await }, move |report| {
        Message::Stopped(serial, attempt, report)
    })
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
        return Err("The account changed; reload SSH before changing saved shells".into());
    }
    let groups = engine.groups().await.map_err(|error| error.to_string())?;
    if engine
        .current_owner()
        .await
        .map_err(|error| error.to_string())?
        != owner
    {
        return Err("The account or device changed while loading saved shells".into());
    }
    Ok(Directory {
        owner,
        services: engine.services().to_vec(),
        groups,
    })
}

async fn start_runtime(
    serial: u64,
    context: &Context,
    intent: Intent,
    expected_owner: ServiceOwner,
) -> StartOutcome {
    let prepared = async {
        let mut engine = engine(context)?;
        let owner = engine
            .current_owner()
            .await
            .map_err(|error| error.to_string())?;
        if owner != expected_owner || owner.account_id != context.account_id {
            return Err("The account or device changed; review the shell again".into());
        }
        if let Intent::Existing(expected) = &intent {
            if engine
                .services()
                .iter()
                .find(|service| service.id == expected.id)
                != Some(expected)
            {
                return Err(
                    "The saved shell changed; refresh and review it before starting".into(),
                );
            }
            if expected.owner.as_ref() != Some(&owner) {
                return Err("Review this saved shell's account ownership before starting".into());
            }
        }
        let terminal = intent.terminal()?;
        let host = if terminal {
            Host::start_terminal(HostConfig::system_shell(None)).await
        } else {
            Host::start(HostConfig::system_shell(None)).await
        }
        .map_err(|error| format!("The local shell could not start: {error}"))?;
        let endpoint = host.endpoint();
        if terminal {
            engine.set_terminal_host(endpoint.clone());
        } else {
            engine.set_controlled_host(endpoint.clone());
        }
        let name = match &intent {
            Intent::Existing(service) => service.name.clone(),
            Intent::New { name, .. } => name.clone(),
        };
        let runtime = Arc::new(Runtime {
            serial,
            context: context.clone(),
            service_id: intent.id().to_owned(),
            new_service: matches!(&intent, Intent::New { .. }),
            creation_failed: AtomicBool::new(false),
            name,
            owner,
            engine: Mutex::new(engine),
            completion: host.completion(),
            cleanup: host.cleanup_status(),
            host: Mutex::new(host),
            host_joined: AtomicBool::new(false),
            publication_joined: AtomicBool::new(false),
            delivered: AtomicBool::new(false),
        });
        Ok::<_, String>((runtime, endpoint.port))
    }
    .await;
    let (mut runtime, port) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return StartOutcome {
                runtime: None,
                service: Err(error),
                cleanup_notices: Vec::new(),
            };
        }
    };
    let service = async {
        let mut engine = runtime.engine.lock().await;
        let service = match intent {
            Intent::Existing(service) => service,
            Intent::New {
                id,
                name,
                group_ids,
            } => engine
                .add_or_update_service_owned(
                    &id,
                    name,
                    "127.0.0.1",
                    port,
                    group_ids,
                    expected_owner.clone(),
                )
                .await
                .map_err(|error| error.to_string())?,
        };
        let report = engine
            .start_service_runtime(&service, &expected_owner)
            .await
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((service, report.cleanup_notices))
    }
    .await;
    // Even an error may have saved intent or acquired a live publication claim.
    // The UI receives this exact engine+Host owner for normal cleanup and retry.
    let (service, cleanup_notices) = match service {
        Ok((service, notices)) => {
            if let Some(runtime) = Arc::get_mut(&mut runtime) {
                runtime.name = service.name.clone();
            }
            (Ok(service), notices)
        }
        Err(error) => (Err(error), Vec::new()),
    };
    StartOutcome {
        runtime: Some(runtime),
        service,
        cleanup_notices,
    }
}

async fn mutate(context: &Context, confirmation: Confirmation) -> Result<(), String> {
    let mut engine = engine(context)?;
    let (service, owner) = match &confirmation {
        Confirmation::Remove(service, owner) | Confirmation::BindOwner(service, owner) => {
            (service, owner)
        }
    };
    if owner.account_id != context.account_id
        || engine
            .current_owner()
            .await
            .map_err(|error| error.to_string())?
            != *owner
    {
        return Err("The account or device changed; review the confirmation again".into());
    }
    match &confirmation {
        Confirmation::Remove(_, _) => engine.remove_service_owned(service, owner).await,
        Confirmation::BindOwner(_, _) => engine.confirm_service_owner(service, owner).await,
    }
    .map_err(|error| error.to_string())
}

fn control_id(state: &State, semantic: impl Into<String>) -> iced::advanced::widget::Id {
    let semantic = semantic.into();
    match &state.context {
        Some(context) => iced::advanced::widget::Id::from(format!(
            "ssh-host-{}-{}-{semantic}",
            context.account_id, context.generation
        )),
        None => iced::advanced::widget::Id::from(format!("ssh-host-signed-out-{semantic}")),
    }
}

fn control<'a>(
    state: &State,
    owner: Option<&Accessibility>,
    id: impl Into<String>,
    label: &'a str,
    action: Option<Message>,
) -> Element<'a, Message> {
    let keyboard_id = control_id(state, id);
    let target = action
        .as_ref()
        .and_then(|message| semantic_adapter::control_target(state, message));
    let content = keyboard::keyboard_control(
        keyboard_id.clone(),
        action.clone(),
        button(label)
            .on_press_maybe(action)
            .padding([8, 12])
            .style(subtle_button_style),
    );
    semantic_adapter::annotated(owner, keyboard_id, label.to_owned(), target, None, content)
}

pub fn view_with_controls<'a>(
    state: &'a State,
    owner: Option<&Accessibility>,
) -> Element<'a, Message> {
    let terminal_supported = Host::terminal_hosting_supported();
    let mutable = can_mutate(state);
    let active_serial = state.active.as_ref().map(|runtime| runtime.serial);
    #[cfg(test)]
    let mutable = mutable && !state.render_running;
    #[cfg(test)]
    let active_serial = active_serial.or(state.render_running.then_some(1));
    let mut body = column![]
        .spacing(12)
        .width(Length::Fill)
        .height(Length::Fill);
    let mut feedback = column![].spacing(8).width(Length::Fill);
    if let Some(notice) = hosting_notice(terminal_supported) {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "host-text-0",
            TextRole::Status,
            (notice).to_string(),
            true,
            text(notice).size(14).wrapping(text::Wrapping::WordOrGlyph),
        ));
    }
    if let Some(error) = shutdown_error(state) {
        feedback = feedback.push(
            column![
                semantic_adapter::label(
                    state,
                    "host-text-1",
                    TextRole::Heading,
                    ("Shell cleanup needs attention").to_string(),
                    false,
                    text("Shell cleanup needs attention").size(16)
                ),
                semantic_adapter::label(
                    state,
                    "host-text-2",
                    TextRole::Status,
                    (error).to_string(),
                    true,
                    text(error).size(14).wrapping(text::Wrapping::WordOrGlyph)
                ),
                control(
                    state,
                    owner,
                    "ssh-host-retry-cleanup",
                    "Retry cleanup",
                    state
                        .closing
                        .is_empty()
                        .then(|| Message::RetryCleanup(cleanup_retry_ids(state)))
                ),
            ]
            .spacing(6),
        );
    }
    if let Some(error) = &state.error {
        feedback = feedback.push(
            column![
                semantic_adapter::label(
                    state,
                    "host-text-3",
                    TextRole::Status,
                    (error).to_string(),
                    true,
                    text(error).size(14).wrapping(text::Wrapping::WordOrGlyph)
                ),
                control(
                    state,
                    owner,
                    "ssh-host-dismiss",
                    "Dismiss",
                    Some(Message::DismissError(error.clone()))
                ),
            ]
            .spacing(6),
        );
    }
    if let Some(status) = &state.status {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "host-text-4",
            TextRole::Status,
            (status).to_string(),
            false,
            text(status).size(13).wrapping(text::Wrapping::WordOrGlyph),
        ));
    }
    if let Some(error) = &state.directory_error {
        feedback = feedback.push(semantic_adapter::label(
            state,
            "host-text-5",
            TextRole::Status,
            (format!("Saved shells could not be refreshed: {error}. Choose Refresh to try again."))
                .to_string(),
            true,
            text(format!(
                "Saved shells could not be refreshed: {error}. Choose Refresh to try again."
            ))
            .size(14)
            .wrapping(text::Wrapping::WordOrGlyph),
        ));
    }
    let mut has_retired_notice = false;
    for (origin, notice) in &state.retired_cleanup {
        if state
            .context
            .as_ref()
            .is_some_and(|current| current.account_id == origin.account_id)
        {
            feedback = feedback.push(semantic_adapter::label(
                state,
                format!(
                    "host-retired-text-6:{}:{}",
                    origin.account_id, origin.generation
                ),
                TextRole::Status,
                (notice).to_string(),
                true,
                text(notice).size(13).wrapping(text::Wrapping::WordOrGlyph),
            ));
            has_retired_notice = true;
        }
    }
    if shutdown_error(state).is_some()
        || state.error.is_some()
        || state.status.is_some()
        || state.directory_error.is_some()
        || has_retired_notice
        || !terminal_supported
    {
        // Arbitrarily long retained diagnostics share one bounded region, so
        // Stop and form confirmation controls remain outside its scroll area.
        body = body.push(
            container(scrollable(feedback).spacing(4).height(Length::Shrink))
                .max_height(128)
                .padding(8)
                .style(elevated_surface_style)
                .width(Length::Fill),
        );
    }
    if let Some(confirmation) = &state.confirmation {
        return body
            .push(confirmation_view(state, owner, confirmation))
            .into();
    }
    if let Some(draft) = &state.draft {
        return body.push(draft_view(state, owner, draft)).into();
    }
    body = body.push(
        row![
            semantic_adapter::label(
                state,
                "host-text-7",
                TextRole::Heading,
                ("Shells on this device").to_string(),
                false,
                text("Shells on this device").size(18).width(Length::Fill)
            ),
            control(
                state,
                owner,
                "ssh-host-refresh",
                "Refresh",
                state
                    .context
                    .as_ref()
                    .filter(|_| state.pending.is_none())
                    .cloned()
                    .map(Message::Refresh)
            ),
            control(
                state,
                owner,
                "ssh-host-new",
                "New shell",
                state
                    .context
                    .as_ref()
                    .filter(|_| mutable && terminal_supported)
                    .cloned()
                    .map(Message::NewShell)
            ),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
    );
    if let Some(serial) = active_serial {
        body = body.push(
            row![
                semantic_adapter::label(
                    state,
                    "host-text-8",
                    TextRole::Status,
                    ("Shell running").to_string(),
                    false,
                    text("Shell running").size(14).width(Length::Fill)
                ),
                control(
                    state,
                    owner,
                    "ssh-host-stop",
                    "Stop shell",
                    Some(Message::Stop(serial))
                ),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    }
    let mut entries = column![].spacing(10).width(Length::Fill);
    match &state.directory {
        Some(directory) if directory.services.is_empty() => {
            let empty = if terminal_supported {
                "Create a shell to make this device available in Centeral. Your own devices have access; sharing with a group is optional."
            } else {
                "No saved shells on this device. Choose Remote shells to connect to another device."
            };
            entries = entries.push(semantic_adapter::label(
                state,
                "host-text-9",
                TextRole::Status,
                (empty).to_string(),
                false,
                text(empty).size(14).wrapping(text::Wrapping::WordOrGlyph),
            ));
        }
        Some(directory) => {
            for service in &directory.services {
                let owned = service.owner.as_ref() == Some(&directory.owner);
                let running = state
                    .active
                    .as_ref()
                    .is_some_and(|runtime| runtime.service_id == service.id);
                #[cfg(test)]
                let running =
                    running || (state.render_running && service.id == "render-host-service");
                let mode = match service.terminal_protocol.as_deref() {
                    Some(PROTOCOL) if !terminal_supported => "Terminal · hosting unavailable",
                    Some(PROTOCOL) => "Terminal",
                    None => "Command stream",
                    Some(_) => "Unsupported protocol",
                };
                let mode = if service.enabled {
                    mode
                } else {
                    "Disabled · removal can be retried"
                };
                let mut entry = column![
                    semantic_adapter::label(
                        state,
                        format!("host-row-text-10:{}", service.id),
                        TextRole::Heading,
                        service.name.to_string(),
                        false,
                        text(&service.name)
                            .size(16)
                            .wrapping(text::Wrapping::WordOrGlyph)
                    ),
                    semantic_adapter::label(
                        state,
                        format!("host-row-text-11:{}", service.id),
                        TextRole::Status,
                        (mode).to_string(),
                        false,
                        text(mode).size(13)
                    ),
                    semantic_adapter::label(
                        state,
                        format!("host-row-text-12:{}", service.id),
                        TextRole::Paragraph,
                        (format!("Service  {}", service.id)).to_string(),
                        false,
                        text(format!("Service  {}", service.id))
                            .size(13)
                            .wrapping(text::Wrapping::WordOrGlyph)
                    ),
                ]
                .spacing(5);
                if service.terminal_protocol.is_none() {
                    let guidance = if terminal_supported {
                        "Command streams use line input. Create a new shell for a full interactive terminal."
                    } else {
                        "This saved command stream can still be started for compatible clients."
                    };
                    entry = entry.push(semantic_adapter::label(
                        state,
                        format!("host-row-text-13:{}", service.id),
                        TextRole::Paragraph,
                        (guidance).to_string(),
                        false,
                        text(guidance)
                            .size(13)
                            .wrapping(text::Wrapping::WordOrGlyph),
                    ));
                }
                if service.owner.is_some() && !owned {
                    entry = entry.push(semantic_adapter::label(state, format!("host-row-text-14:{}",service.id), TextRole::Paragraph, ("Saved for another account or device. It can only be started by that owner.").to_string(), false, text("Saved for another account or device. It can only be started by that owner.").size(13).wrapping(text::Wrapping::WordOrGlyph)));
                }
                if let Some(owner) = &service.owner {
                    entry = entry.push(semantic_adapter::label(
                        state,
                        format!("host-row-text-15:{}", service.id),
                        TextRole::Paragraph,
                        (format!("Account  {}\nDevice  {}", owner.account_id, owner.device_id))
                            .to_string(),
                        false,
                        text(format!(
                            "Account  {}\nDevice  {}",
                            owner.account_id, owner.device_id
                        ))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    ));
                } else {
                    entry = entry.push(semantic_adapter::label(
                        state,
                        format!("host-row-text-16:{}", service.id),
                        TextRole::Paragraph,
                        ("This saved shell needs an account ownership review.").to_string(),
                        false,
                        text("This saved shell needs an account ownership review.").size(13),
                    ));
                }
                for id in &service.group_ids {
                    let label = directory
                        .groups
                        .iter()
                        .find(|group| group.id == *id)
                        .map(|group| format!("Shared with {}", group.name))
                        .unwrap_or_else(|| format!("Unavailable group  {id}"));
                    entry = entry.push(semantic_adapter::label(
                        state,
                        format!("host-row-group-text-17:{}:{id}", service.id),
                        TextRole::Paragraph,
                        (label).to_string(),
                        false,
                        text(label).size(13).wrapping(text::Wrapping::WordOrGlyph),
                    ));
                }
                let actions = if service.owner.is_none() {
                    row![control(
                        state,
                        owner,
                        format!("ssh-host-owner-{}", service.id),
                        "Review account",
                        state.context.as_ref().filter(|_| mutable).map(|context| {
                            Message::RequestConfirmation(
                                context.clone(),
                                Confirmation::BindOwner(service.clone(), directory.owner.clone()),
                            )
                        }),
                    )]
                } else {
                    row![
                        control(
                            state,
                            owner,
                            format!("ssh-host-start-{}", service.id),
                            if running { "Running" } else { "Start" },
                            state
                                .context
                                .as_ref()
                                .filter(|_| mutable
                                    && owned
                                    && service_can_start(service, terminal_supported))
                                .map(|context| Message::Start(
                                    context.clone(),
                                    service.clone(),
                                    directory.owner.clone(),
                                )),
                        ),
                        control(
                            state,
                            owner,
                            format!("ssh-host-remove-{}", service.id),
                            "Remove",
                            state
                                .context
                                .as_ref()
                                .filter(|_| mutable && owned)
                                .map(|context| Message::RequestConfirmation(
                                    context.clone(),
                                    Confirmation::Remove(service.clone(), directory.owner.clone()),
                                )),
                        ),
                    ]
                    .spacing(8)
                };
                entries = entries.push(semantic_adapter::group(
                    state,
                    format!("host-row:{}", service.id),
                    service.name.clone(),
                    container(entry.push(actions))
                        .style(surface_style)
                        .padding(12)
                        .width(Length::Fill),
                ));
            }
        }
        None => {
            entries = entries.push(semantic_adapter::label(
                state,
                "host-text-18",
                TextRole::Status,
                (if state.context.is_none() {
                    "Sign in to manage this device's shells."
                } else if state.pending.is_none() {
                    "Saved shells are unavailable. Choose Refresh to try again."
                } else {
                    "Loading saved shells..."
                })
                .to_string(),
                false,
                text(if state.context.is_none() {
                    "Sign in to manage this device's shells."
                } else if state.pending.is_none() {
                    "Saved shells are unavailable. Choose Refresh to try again."
                } else {
                    "Loading saved shells..."
                })
                .size(14),
            ));
        }
    }
    body.push(scrollable(entries).height(Length::Fill)).into()
}

#[cfg(test)]
pub fn render_fixture(context: Context, status: &str) -> State {
    let owner = ServiceOwner {
        account_id: context.account_id.clone(),
        device_id: "2".repeat(64),
    };
    let service = ServiceConfig {
        terminal_protocol: Some(PROTOCOL.into()),
        id: "render-host-service".into(),
        name: "Rendered hosting shell".into(),
        host: "127.0.0.1".into(),
        port: 0,
        group_ids: Vec::new(),
        enabled: true,
        owner: Some(owner.clone()),
    };
    State {
        context: Some(context),
        directory: Some(Directory {
            owner,
            services: vec![service],
            groups: Vec::new(),
        }),
        status: Some(status.into()),
        // Presentation only: no Host, Engine, task, socket or runtime is created.
        render_running: true,
        ..State::default()
    }
}

#[cfg(test)]
pub fn render_fixture_failed_creation(state: &mut State, error: &str) {
    state.render_running = false;
    state.error = Some(error.into());
}

fn draft_view<'a>(
    state: &'a State,
    owner: Option<&Accessibility>,
    draft: &'a Draft,
) -> Element<'a, Message> {
    let Some(context) = &state.context else {
        return semantic_adapter::label(
            state,
            "host-text-19",
            TextRole::Paragraph,
            ("Sign in to manage this device's shells.").to_string(),
            false,
            text("Sign in to manage this device's shells."),
        );
    };
    let enabled = state.pending.is_none() && can_mutate(state);
    let input_context = context.clone();
    let input_draft_id = draft.id.clone();
    let mut fields = column![
        semantic_adapter::label(state, "host-text-20", TextRole::Heading, ("New shell").to_string(), false, text("New shell").size(18)),
        semantic_adapter::label(state, "host-text-21", TextRole::Label, ("Name (optional)").to_string(), false, text("Name (optional)").size(14)),
        semantic_adapter::name_input(state, owner, text_input("This device", &draft.name)
            .id(control_id(state, "ssh-host-name"))
            .style(text_input_style)
            .on_input_maybe(enabled.then_some(move |name| {
                Message::NameChanged(input_context.clone(), input_draft_id.clone(), name)
            }))
            .padding(10)),
        semantic_adapter::label(state, "host-text-22", TextRole::Heading, ("Access").to_string(), false, text("Access").size(14)),
        semantic_adapter::label(state, "host-text-23", TextRole::Paragraph, ("Your own devices can connect. Select groups only when you want to share this shell.").to_string(), false, text("Your own devices can connect. Select groups only when you want to share this shell.")
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)),
    ]
    .spacing(8);
    if let Some(directory) = &state.directory {
        for group in &directory.groups {
            let id = group.id.clone();
            let selected = draft.group_ids.contains(&id);
            let action = enabled.then(|| {
                Message::ToggleGroup(context.clone(), draft.id.clone(), id.clone(), !selected)
            });
            let toggle_context = context.clone();
            let toggle_draft_id = draft.id.clone();
            let toggle = checkbox(selected)
                .label(&group.name)
                .on_toggle_maybe(enabled.then_some(move |checked| {
                    Message::ToggleGroup(
                        toggle_context.clone(),
                        toggle_draft_id.clone(),
                        id.clone(),
                        checked,
                    )
                }));
            let target = action
                .as_ref()
                .and_then(|message| semantic_adapter::control_target(state, message));
            let keyboard_id = control_id(state, format!("ssh-host-group-{}", group.id));
            let content = keyboard::keyboard_control(keyboard_id.clone(), action, toggle);
            fields = fields.push(semantic_adapter::annotated(
                owner,
                keyboard_id,
                group.name.clone(),
                target,
                Some(selected),
                content,
            ));
        }
        for id in draft
            .group_ids
            .iter()
            .filter(|id| !directory.groups.iter().any(|group| &group.id == *id))
        {
            fields = fields.push(
                row![
                    semantic_adapter::label(
                        state,
                        format!("host-draft-unavailable-24:{id}"),
                        TextRole::Paragraph,
                        (format!("Unavailable group  {id}")).to_string(),
                        false,
                        text(format!("Unavailable group  {id}"))
                            .size(13)
                            .width(Length::Fill)
                            .wrapping(text::Wrapping::WordOrGlyph)
                    ),
                    control(
                        state,
                        owner,
                        format!("ssh-host-unavailable-{id}"),
                        "Remove selection",
                        enabled.then(|| Message::ToggleGroup(
                            context.clone(),
                            draft.id.clone(),
                            id.clone(),
                            false
                        ))
                    ),
                ]
                .spacing(8),
            );
        }
    }
    let content = column![
        scrollable(fields).height(Length::Fill),
        row![
            control(
                state,
                owner,
                "ssh-host-create",
                if state.pending.is_some() {
                    "Starting..."
                } else {
                    "Create and start"
                },
                (enabled && Host::terminal_hosting_supported())
                    .then(|| Message::CreateAndStart(context.clone(), draft.clone()))
            ),
            control(
                state,
                owner,
                "ssh-host-cancel-draft",
                "Cancel",
                state
                    .pending
                    .is_none()
                    .then(|| Message::CancelDraft(context.clone(), draft.id.clone()))
            ),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .height(Length::Fill);
    semantic_adapter::group(state, "host-draft", "New shell".to_owned(), content)
}

fn confirmation_view<'a>(
    state: &'a State,
    accessibility: Option<&Accessibility>,
    confirmation: &'a Confirmation,
) -> Element<'a, Message> {
    let Some(context) = &state.context else {
        return semantic_adapter::label(
            state,
            "host-text-25",
            TextRole::Paragraph,
            ("Sign in to review this saved shell.").to_string(),
            false,
            text("Sign in to review this saved shell."),
        );
    };
    let (title, explanation, label, service, owner) = match confirmation {
        Confirmation::Remove(service, owner) => (
            "Remove this saved shell?",
            "This removes its saved settings and publication. Existing user files are unchanged.",
            "Remove shell",
            service,
            owner,
        ),
        Confirmation::BindOwner(service, owner) => (
            "Use this saved shell with this account?",
            "Confirm the account and device below. This saves ownership only; the shell starts when you choose Start.",
            "Confirm account",
            service,
            owner,
        ),
    };
    let details = column![
        semantic_adapter::label(
            state,
            "host-text-26",
            TextRole::Heading,
            (title).to_string(),
            false,
            text(title).size(18)
        ),
        semantic_adapter::label(
            state,
            "host-text-27",
            TextRole::Heading,
            service.name.to_string(),
            false,
            text(&service.name)
                .size(16)
                .wrapping(text::Wrapping::WordOrGlyph)
        ),
        semantic_adapter::label(
            state,
            "host-text-28",
            TextRole::Paragraph,
            (explanation).to_string(),
            false,
            text(explanation)
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
        ),
        semantic_adapter::label(
            state,
            "host-text-29",
            TextRole::Paragraph,
            (format!(
                "Service  {}\nAccount  {}\nDevice  {}",
                service.id, owner.account_id, owner.device_id
            ))
            .to_string(),
            false,
            text(format!(
                "Service  {}\nAccount  {}\nDevice  {}",
                service.id, owner.account_id, owner.device_id
            ))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
        ),
    ]
    .spacing(10);
    let content = column![
        scrollable(details).height(Length::Fill),
        row![
            control(
                state,
                accessibility,
                "ssh-host-confirm",
                label,
                can_mutate(state).then(|| Message::Confirm(context.clone(), confirmation.clone()))
            ),
            control(
                state,
                accessibility,
                "ssh-host-cancel-confirm",
                "Cancel",
                state
                    .pending
                    .is_none()
                    .then(|| Message::CancelConfirmation(context.clone(), confirmation.clone()))
            ),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .height(Length::Fill);
    semantic_adapter::group(state, "host-confirmation", title.to_owned(), content)
}

#[derive(Clone)]
struct HostSubscription {
    serial: u64,
    completion: watch::Receiver<Option<Result<(), String>>>,
    cleanup: watch::Receiver<CleanupStatus>,
}

impl Hash for HostSubscription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.serial.hash(state);
    }
}

pub fn subscription(state: &State) -> Subscription<Message> {
    state
        .active
        .as_ref()
        .map_or_else(Subscription::none, |runtime| {
            Subscription::run_with(
                HostSubscription {
                    serial: runtime.serial,
                    completion: runtime.completion.clone(),
                    cleanup: runtime.cleanup.clone(),
                },
                host_stream,
            )
        })
}

fn host_stream(data: &HostSubscription) -> futures::stream::BoxStream<'static, Message> {
    let serial = data.serial;
    let mut completion = data.completion.clone();
    let mut cleanup = data.cleanup.clone();
    iced::stream::channel(1, async move |mut output| {
        let initial_cleanup = cleanup.borrow_and_update().clone();
        if initial_cleanup.pending() {
            let _ = output.send(Message::HostCleanup(serial, initial_cleanup)).await;
        }
        let mut cleanup_open = true;
        let result = loop {
            let result = completion.borrow().clone();
            if let Some(result) = result { break result; }
            tokio::select! {
                result = completion.changed() => if result.is_err() {
                    break Err("The local shell host ended without a completion result".into());
                },
                result = cleanup.changed(), if cleanup_open => {
                    if result.is_err() { cleanup_open = false; }
                    else {
                        let status = cleanup.borrow_and_update().clone();
                        if output.send(Message::HostCleanup(serial, status)).await.is_err() { return; }
                    }
                },
            }
        };
        let _ = output.send(Message::HostEnded(serial, result)).await;
    }).boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(generation: u64) -> Context {
        Context {
            account_id: "test-account".into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 9,
                token: "test-only-unused-token".into(),
            },
            config_dir: std::path::PathBuf::from("unused-test-config"),
        }
    }

    fn directory() -> Directory {
        let owner = ServiceOwner {
            account_id: "test-account".into(),
            device_id: "test-device".into(),
        };
        let service = ServiceConfig {
            id: "saved-shell".into(),
            name: "Saved shell".into(),
            host: "127.0.0.1".into(),
            port: 9,
            group_ids: Vec::new(),
            enabled: true,
            owner: Some(owner.clone()),
            terminal_protocol: Some(PROTOCOL.into()),
        };
        Directory {
            owner,
            services: vec![service],
            groups: Vec::new(),
        }
    }

    pub(super) fn ready() -> State {
        State {
            context: Some(context(2)),
            directory: Some(directory()),
            ..State::default()
        }
    }

    #[test]
    fn queued_create_from_old_provider_generation_cannot_start_new_generation() {
        let mut state = ready();
        let draft = Draft {
            id: "draft".into(),
            name: "".into(),
            group_ids: BTreeSet::new(),
        };
        state.draft = Some(draft.clone());
        let _ = update(
            &mut state,
            Message::CreateAndStart(context(1), draft.clone()),
        );
        assert!(state.pending.is_none());
        assert_eq!(state.draft, Some(draft));
        assert!(state.status.is_none());
    }

    #[test]
    fn queued_create_does_not_submit_a_replacement_draft() {
        let mut state = ready();
        let prior = Draft {
            id: "prior-draft".into(),
            name: "Old".into(),
            group_ids: BTreeSet::new(),
        };
        let current = Draft {
            id: "current-draft".into(),
            name: "Current".into(),
            group_ids: BTreeSet::new(),
        };
        state.draft = Some(current.clone());
        let _ = update(&mut state, Message::CreateAndStart(context(2), prior));
        assert!(state.pending.is_none());
        assert_eq!(state.draft, Some(current));
    }

    #[test]
    fn queued_start_does_not_read_a_newer_service_under_the_same_id() {
        let mut state = ready();
        let directory = state.directory.as_mut().unwrap();
        let captured = directory.services[0].clone();
        let owner = directory.owner.clone();
        directory.services[0].group_ids = vec!["newly-selected-group".into()];
        let _ = update(&mut state, Message::Start(context(2), captured, owner));
        assert!(state.pending.is_none());
        assert!(state.active.is_none());
        assert_eq!(
            state.directory.as_ref().unwrap().services[0].group_ids,
            vec!["newly-selected-group".to_owned()]
        );
    }

    #[test]
    fn queued_confirm_cannot_approve_a_replacement_confirmation() {
        let mut state = ready();
        let directory = state.directory.as_mut().unwrap();
        let prior = Confirmation::Remove(directory.services[0].clone(), directory.owner.clone());
        directory.services[0].name = "Updated shell".into();
        let current = Confirmation::Remove(directory.services[0].clone(), directory.owner.clone());
        state.confirmation = Some(current.clone());
        let _ = update(&mut state, Message::Confirm(context(2), prior));
        assert!(state.pending.is_none());
        assert_eq!(state.confirmation, Some(current));
    }

    #[tokio::test]
    async fn failed_new_start_cleanup_never_claims_saved_settings() {
        async fn pending_start(new_service: bool) -> (State, Arc<Runtime>, tempfile::TempDir) {
            let root = tempfile::tempdir().unwrap();
            let mut state = ready();
            let saved = state.directory.as_ref().unwrap().services[0].clone();
            let intent = if new_service {
                Intent::New {
                    id: "failed-new-shell".into(),
                    name: "Failed new shell".into(),
                    group_ids: vec!["removed-group".into()],
                }
            } else {
                Intent::Existing(saved)
            };
            if let Intent::New {
                id,
                name,
                group_ids,
            } = &intent
            {
                state.draft = Some(Draft {
                    id: id.clone(),
                    name: name.clone(),
                    group_ids: group_ids.iter().cloned().collect(),
                });
            }
            // Admit the real start and capture its pending identity without polling
            // its engine task. A private Host is normally joined before it is used
            // as the completion fixture; no shell session or Provider is contacted.
            assert_eq!(start(&mut state, intent.clone()).units(), 1);
            let serial = state.pending.as_ref().unwrap().serial;
            let mut host = Host::start(HostConfig::system_shell(None)).await.unwrap();
            host.shutdown_retained().await.unwrap();
            assert!(host.is_joined());
            let runtime = Arc::new(Runtime {
                serial,
                context: context(2),
                service_id: intent.id().into(),
                new_service,
                creation_failed: AtomicBool::new(false),
                name: "Completion fixture".into(),
                owner: state.directory.as_ref().unwrap().owner.clone(),
                engine: Mutex::new(SshEngine::open(root.path().join("shells")).unwrap()),
                completion: host.completion(),
                cleanup: host.cleanup_status(),
                host: Mutex::new(host),
                host_joined: AtomicBool::new(true),
                publication_joined: AtomicBool::new(true),
                delivered: AtomicBool::new(false),
            });
            (state, runtime, root)
        }

        for saved_after_failure in [false, true] {
            for dismiss_error in [false, true] {
                let (mut state, runtime, _root) = pending_start(true).await;
                let serial = runtime.serial;
                let outcome = StartOutcome {
                    runtime: Some(runtime.clone()),
                    service: Err("Selected group is unavailable".into()),
                    cleanup_notices: Vec::new(),
                };
                assert_eq!(
                    update(
                        &mut state,
                        Message::Started(serial, context(2), outcome.clone())
                    )
                    .units(),
                    1
                );
                assert!(runtime.creation_failed.load(Ordering::Acquire));
                assert!(state.draft.is_none() && state.active.is_none());
                assert!(
                    state
                        .error
                        .as_deref()
                        .unwrap()
                        .contains("Saved settings may exist")
                );
                let original_error = state.error.clone();
                assert_eq!(
                    update(&mut state, Message::Started(serial, context(2), outcome)).units(),
                    0
                );
                let attempt = state.closing[&serial].0;
                assert_eq!(
                    update(
                        &mut state,
                        Message::Stopped(
                            serial,
                            attempt + 1,
                            StopReport {
                                host_joined: true,
                                ..StopReport::default()
                            }
                        )
                    )
                    .units(),
                    0
                );
                assert!(state.closing.contains_key(&serial) && state.status.is_none());
                if dismiss_error {
                    let _ = update(
                        &mut state,
                        Message::DismissError(original_error.clone().unwrap()),
                    );
                }
                let _ = update(
                    &mut state,
                    Message::Stopped(
                        serial,
                        attempt,
                        StopReport {
                            publication_error: Some("Retained publication cleanup failure".into()),
                            host_joined: true,
                            ..StopReport::default()
                        },
                    ),
                );
                assert!(state.failed_cleanup.contains_key(&serial));
                assert!(state.status.is_none());
                let ids = cleanup_retry_ids(&state);
                assert_eq!(update(&mut state, Message::RetryCleanup(ids)).units(), 1);
                let retry_attempt = state.closing[&serial].0;
                assert_ne!(attempt, retry_attempt);
                assert!(runtime.creation_failed.load(Ordering::Acquire));
                assert_eq!(
                    update(
                        &mut state,
                        Message::Stopped(
                            serial,
                            retry_attempt,
                            StopReport {
                                host_joined: true,
                                ..StopReport::default()
                            }
                        )
                    )
                    .units(),
                    1
                );
                assert!(state.closing.is_empty() && state.failed_cleanup.is_empty());
                assert_eq!(
                    state.status.as_deref(),
                    Some("Shell startup cleanup finished.")
                );
                assert_eq!(
                    state.error,
                    if dismiss_error { None } else { original_error }
                );
                let mut refreshed = directory();
                if saved_after_failure {
                    let mut saved = refreshed.services[0].clone();
                    saved.id = runtime.service_id.clone();
                    refreshed.services.push(saved);
                }
                let refresh = state.pending.as_ref().unwrap().serial;
                let _ = update(
                    &mut state,
                    Message::Loaded(refresh, context(2), Ok(refreshed)),
                );
                assert!(state.draft.is_none() && state.pending.is_none());
                assert_eq!(
                    state.directory.as_ref().unwrap().services.len(),
                    if saved_after_failure { 2 } else { 1 }
                );
                assert_eq!(
                    state.status.as_deref(),
                    Some("Shell startup cleanup finished.")
                );
                // A duplicate completion cannot overwrite subsequent feedback.
                state.status = Some("Newer operation".into());
                let _ = update(
                    &mut state,
                    Message::Stopped(
                        serial,
                        retry_attempt,
                        StopReport {
                            host_joined: true,
                            ..StopReport::default()
                        },
                    ),
                );
                assert_eq!(state.status.as_deref(), Some("Newer operation"));
            }
        }

        let (mut retired, runtime, _root) = pending_start(true).await;
        retired.context = Some(context(3));
        retired.status = Some("Current provider status".into());
        let _ = update(
            &mut retired,
            Message::Started(
                runtime.serial,
                context(2),
                StartOutcome {
                    runtime: Some(runtime.clone()),
                    service: Err("Retired new start failed".into()),
                    cleanup_notices: Vec::new(),
                },
            ),
        );
        assert!(runtime.creation_failed.load(Ordering::Acquire));
        let attempt = retired.closing[&runtime.serial].0;
        let _ = update(
            &mut retired,
            Message::Stopped(
                runtime.serial,
                attempt,
                StopReport {
                    host_joined: true,
                    ..StopReport::default()
                },
            ),
        );
        assert_eq!(retired.status.as_deref(), Some("Current provider status"));

        for (new_service, failed) in [(true, false), (false, false), (false, true)] {
            let (mut state, runtime, _root) = pending_start(new_service).await;
            let mut service = state.directory.as_ref().unwrap().services[0].clone();
            service.id = runtime.service_id.clone();
            let _ = update(
                &mut state,
                Message::Started(
                    runtime.serial,
                    context(2),
                    StartOutcome {
                        runtime: Some(runtime.clone()),
                        service: if failed {
                            Err("Existing shell could not start".into())
                        } else {
                            Ok(service)
                        },
                        cleanup_notices: Vec::new(),
                    },
                ),
            );
            assert!(!runtime.creation_failed.load(Ordering::Acquire));
            if !failed {
                assert!(state.active.is_some());
                let _ = update(&mut state, Message::Stop(runtime.serial));
            }
            let attempt = state.closing[&runtime.serial].0;
            let _ = update(
                &mut state,
                Message::Stopped(
                    runtime.serial,
                    attempt,
                    StopReport {
                        host_joined: true,
                        ..StopReport::default()
                    },
                ),
            );
            assert_eq!(
                state.status.as_deref(),
                Some("Shell stopped. Its saved settings are retained.")
            );
        }
    }

    #[test]
    fn mutation_completion_clears_obsolete_status_only_for_accepted_success() {
        const STOPPED: &str = "Shell stopped. Its saved settings are retained.";
        fn pending_removal() -> (State, u64) {
            let mut state = ready();
            let saved = state.directory.as_ref().unwrap();
            let confirmation = Confirmation::Remove(saved.services[0].clone(), saved.owner.clone());
            state.confirmation = Some(confirmation.clone());
            state.status = Some(STOPPED.into());
            state.error = Some("Prior operation failed".into());
            // Admit the real confirmation, but drop its task without polling an Engine.
            assert_eq!(
                update(&mut state, Message::Confirm(context(2), confirmation)).units(),
                1
            );
            let serial = state.pending.as_ref().unwrap().serial;
            (state, serial)
        }

        let (mut state, serial) = pending_removal();
        assert_eq!(
            update(&mut state, Message::Mutated(serial, context(2), Ok(()))).units(),
            1
        );
        assert!(state.status.is_none() && state.error.is_none() && state.confirmation.is_none());
        let refresh_serial = state
            .pending
            .as_ref()
            .expect("accepted mutation refreshes metadata")
            .serial;
        assert_ne!(refresh_serial, serial);
        let mut removed = directory();
        removed.services.clear();
        assert_eq!(
            update(
                &mut state,
                Message::Loaded(refresh_serial, context(2), Ok(removed))
            )
            .units(),
            0
        );
        assert!(state.pending.is_none() && state.status.is_none());
        assert!(state.directory.as_ref().unwrap().services.is_empty());
        state.status = Some("Newer status".into());
        state.error = Some("Newer failure".into());
        assert_eq!(
            update(&mut state, Message::Mutated(serial, context(2), Ok(()))).units(),
            0
        );
        assert_eq!(state.status.as_deref(), Some("Newer status"));
        assert_eq!(state.error.as_deref(), Some("Newer failure"));

        let (mut failed, serial) = pending_removal();
        assert_eq!(
            update(
                &mut failed,
                Message::Mutated(serial, context(2), Err("Removal failed".into()))
            )
            .units(),
            1
        );
        assert_eq!(failed.status.as_deref(), Some(STOPPED));
        assert_eq!(failed.error.as_deref(), Some("Removal failed"));
        assert!(failed.confirmation.is_none());
        let refresh_serial = failed.pending.as_ref().unwrap().serial;
        assert_eq!(
            update(
                &mut failed,
                Message::Loaded(refresh_serial, context(2), Ok(directory()))
            )
            .units(),
            0
        );
        assert_eq!(failed.status.as_deref(), Some(STOPPED));
        assert_eq!(failed.error.as_deref(), Some("Removal failed"));

        for success in [true, false] {
            for stale_serial in [true, false] {
                let (mut stale, serial) = pending_removal();
                let confirmation = stale.confirmation.clone();
                let (incoming_serial, incoming_context) = if stale_serial {
                    (serial + 1, context(2))
                } else {
                    (serial, context(1))
                };
                let result = if success {
                    Ok(())
                } else {
                    Err("Stale failure".into())
                };
                assert_eq!(
                    update(
                        &mut stale,
                        Message::Mutated(incoming_serial, incoming_context, result)
                    )
                    .units(),
                    0
                );
                assert_eq!(stale.pending.as_ref().unwrap().serial, serial);
                assert_eq!(stale.confirmation, confirmation);
                assert_eq!(stale.status.as_deref(), Some(STOPPED));
                assert_eq!(stale.error.as_deref(), Some("Prior operation failed"));
            }
            let (mut unrelated, serial) = pending_removal();
            unrelated.context = Some(context(3));
            unrelated.status = Some("Current provider status".into());
            unrelated.error = Some("Current provider failure".into());
            let confirmation = unrelated.confirmation.clone();
            let result = if success {
                Ok(())
            } else {
                Err("Retired provider failure".into())
            };
            assert_eq!(
                update(&mut unrelated, Message::Mutated(serial, context(2), result)).units(),
                0
            );
            assert!(
                unrelated.pending.is_none(),
                "matching old work settles without owning new feedback"
            );
            assert_eq!(unrelated.confirmation, confirmation);
            assert_eq!(unrelated.status.as_deref(), Some("Current provider status"));
            assert_eq!(unrelated.error.as_deref(), Some("Current provider failure"));
        }
    }

    #[test]
    fn metadata_refresh_preserves_the_operation_failure_that_triggered_it() {
        let mut state = ready();
        state.pending = Some(Pending {
            serial: 4,
            context: context(2),
            creation: None,
        });
        state.error = Some("Publication failed; saved settings were retained".into());
        let _ = update(&mut state, Message::Loaded(4, context(2), Ok(directory())));
        assert!(state.pending.is_none());
        assert_eq!(
            state.error.as_deref(),
            Some("Publication failed; saved settings were retained")
        );
        assert_eq!(state.directory.as_ref().unwrap().services.len(), 1);
    }

    #[test]
    fn disabled_or_unknown_protocol_rows_cannot_start_from_queued_actions() {
        for protocol in [
            Some(PROTOCOL.to_owned()),
            Some("future-terminal.v2".to_owned()),
        ] {
            let mut state = ready();
            let directory = state.directory.as_mut().unwrap();
            directory.services[0].enabled = protocol.as_deref() != Some(PROTOCOL);
            directory.services[0].terminal_protocol = protocol;
            let service = directory.services[0].clone();
            let owner = directory.owner.clone();
            let _ = update(&mut state, Message::Start(context(2), service, owner));
            assert!(state.pending.is_none());
            assert!(state.active.is_none());
        }
    }

    #[test]
    fn unavailable_terminal_hosting_rejects_new_create_and_saved_start_before_work() {
        let mut state = ready();
        let _ = update_with_capability(&mut state, Message::NewShell(context(2)), false);
        assert!(state.draft.is_none());
        let draft = Draft {
            id: "uncommitted-draft".into(),
            name: "Keep this draft".into(),
            group_ids: BTreeSet::new(),
        };
        state.draft = Some(draft.clone());
        let _ = update_with_capability(
            &mut state,
            Message::CreateAndStart(context(2), draft.clone()),
            false,
        );
        assert_eq!(state.draft, Some(draft));
        let directory = state.directory.as_ref().unwrap();
        let service = directory.services[0].clone();
        let owner = directory.owner.clone();
        let _ = update_with_capability(
            &mut state,
            Message::Start(context(2), service.clone(), owner),
            false,
        );
        assert!(state.pending.is_none());
        assert!(state.active.is_none());
        assert!(state.status.is_none());
        assert_eq!(state.sequence, 0);
        assert_eq!(state.directory.as_ref().unwrap().services, vec![service]);
    }

    #[test]
    fn unavailable_terminal_hosting_preserves_legacy_start_and_remove_admission() {
        let mut state = ready();
        state.directory.as_mut().unwrap().services[0].terminal_protocol = None;
        let directory = state.directory.as_ref().unwrap();
        let service = directory.services[0].clone();
        let owner = directory.owner.clone();
        // The returned task is not polled: this tests admission without opening
        // a host, Provider connection or saved configuration.
        let _ = update_with_capability(
            &mut state,
            Message::Start(context(2), service.clone(), owner),
            false,
        );
        assert!(state.pending.is_some());
        assert!(state.pending.as_ref().unwrap().creation.is_none());
        assert!(state.active.is_none());
        assert_eq!(state.directory.as_ref().unwrap().services, vec![service]);

        let mut state = ready();
        let directory = state.directory.as_ref().unwrap();
        let confirmation =
            Confirmation::Remove(directory.services[0].clone(), directory.owner.clone());
        let _ = update_with_capability(
            &mut state,
            Message::RequestConfirmation(context(2), confirmation.clone()),
            false,
        );
        assert_eq!(state.confirmation, Some(confirmation));
        assert!(state.pending.is_none());
    }

    #[test]
    fn hosting_capability_preserves_exact_saved_protocol_and_enabled_rules() {
        let mut service = directory().services.remove(0);
        assert!(service_can_start(&service, true));
        assert!(!service_can_start(&service, false));
        service.terminal_protocol = None;
        assert!(service_can_start(&service, true));
        assert!(service_can_start(&service, false));
        service.enabled = false;
        assert!(!service_can_start(&service, true));
        assert!(!service_can_start(&service, false));
        service.enabled = true;
        service.terminal_protocol = Some("future-terminal.v2".into());
        assert!(!service_can_start(&service, true));
        assert!(!service_can_start(&service, false));
        assert!(hosting_notice(true).is_none());
        assert!(
            hosting_notice(false)
                .unwrap()
                .contains("connect to remote terminals")
        );
    }

    fn draft() -> Draft {
        Draft {
            id: "saved-shell".into(),
            name: "Unsaved name".into(),
            group_ids: ["selected-group".into()].into_iter().collect(),
        }
    }

    #[test]
    fn restart_restores_exact_same_account_draft_without_republishing() {
        let mut state = ready();
        state.draft = Some(draft());
        state.error = Some("Earlier operation needs review".into());
        let _ = suspend_context(&mut state);
        assert!(state.context.is_none());
        assert!(state.draft.is_none());
        let _ = set_context(&mut state, Some(context(3)));
        assert_eq!(state.draft, Some(draft()));
        assert_eq!(
            state.error.as_deref(),
            Some("Earlier operation needs review")
        );
        assert!(state.active.is_none());
        assert!(state.directory.is_none());
        assert!(state.pending.as_ref().unwrap().creation.is_none());
    }

    #[test]
    fn explicit_logout_clears_held_draft_even_when_already_suspended() {
        let mut state = ready();
        state.draft = Some(draft());
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, None);
        assert!(state.suspended.is_none());
        let _ = set_context(&mut state, Some(context(3)));
        assert!(state.draft.is_none());
    }

    #[test]
    fn different_account_does_not_receive_a_suspended_draft_or_error() {
        let mut state = ready();
        state.draft = Some(draft());
        state.error = Some("Old account operation".into());
        let _ = suspend_context(&mut state);
        let mut next = context(3);
        next.account_id = "other-account".into();
        let _ = set_context(&mut state, Some(next));
        assert!(state.draft.is_none());
        assert!(state.suspended.is_none());
        assert!(state.error.is_none());
    }

    #[test]
    fn late_saved_result_consumes_the_exact_already_restored_draft() {
        let mut state = ready();
        state.draft = Some(draft());
        state.pending = Some(Pending {
            serial: 40,
            context: context(2),
            creation: Some(draft()),
        });
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context(3)));
        assert_eq!(state.draft, Some(draft()));
        // A saved result still consumes its submitted draft if the runtime
        // owner is missing: it must never offer to save that row again.
        let outcome = StartOutcome {
            runtime: None,
            service: Ok(directory().services.remove(0)),
            cleanup_notices: Vec::new(),
        };
        let _ = update(&mut state, Message::Started(40, context(2), outcome));
        assert!(state.draft.is_none());
        assert!(state.suspended.is_none());
        assert!(state.active.is_none());
        assert!(
            state
                .error
                .as_deref()
                .unwrap()
                .contains("without a runtime owner")
        );
    }

    #[test]
    fn pre_host_start_failure_during_suspend_keeps_input_and_error() {
        let mut state = ready();
        state.draft = Some(draft());
        state.pending = Some(Pending {
            serial: 41,
            context: context(2),
            creation: Some(draft()),
        });
        let _ = suspend_context(&mut state);
        let outcome = StartOutcome {
            runtime: None,
            service: Err("Host could not start".into()),
            cleanup_notices: Vec::new(),
        };
        let _ = update(&mut state, Message::Started(41, context(2), outcome));
        let _ = set_context(&mut state, Some(context(3)));
        assert_eq!(state.draft, Some(draft()));
        assert_eq!(state.error.as_deref(), Some("Host could not start"));
    }

    #[test]
    fn late_result_after_explicit_logout_cannot_restore_input_or_old_error() {
        let mut state = ready();
        state.draft = Some(draft());
        state.pending = Some(Pending {
            serial: 42,
            context: context(2),
            creation: Some(draft()),
        });
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, None);
        let _ = set_context(&mut state, Some(context(3)));
        let outcome = StartOutcome {
            runtime: None,
            service: Err("Old host failure".into()),
            cleanup_notices: Vec::new(),
        };
        let _ = update(&mut state, Message::Started(42, context(2), outcome));
        assert!(state.draft.is_none());
        assert!(state.suspended.is_none());
        assert!(state.error.is_none());
    }

    #[test]
    fn repeated_suspend_keeps_original_pending_failure_provenance() {
        let mut state = ready();
        state.draft = Some(draft());
        state.pending = Some(Pending {
            serial: 43,
            context: context(2),
            creation: Some(draft()),
        });
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context(3)));
        let _ = suspend_context(&mut state);
        let outcome = StartOutcome {
            runtime: None,
            service: Err("Original host failure".into()),
            cleanup_notices: Vec::new(),
        };
        let _ = update(&mut state, Message::Started(43, context(2), outcome));
        let _ = set_context(&mut state, Some(context(4)));
        assert_eq!(state.draft, Some(draft()));
        assert_eq!(state.error.as_deref(), Some("Original host failure"));
    }

    #[test]
    fn predecessor_archive_requires_both_joins_and_exact_origin() {
        let retired = context(2);
        let next = context(3);
        assert!(joined_predecessor(&retired, &next, &retired, true, true));
        assert!(!joined_predecessor(&retired, &next, &retired, false, true));
        assert!(!joined_predecessor(&retired, &next, &retired, true, false));
        assert!(!joined_predecessor(
            &retired, &retired, &retired, true, true
        ));
        let mut different_endpoint = retired.clone();
        different_endpoint.endpoint.port += 1;
        assert!(!joined_predecessor(
            &retired,
            &next,
            &different_endpoint,
            true,
            true
        ));
        let mut different_account = retired.clone();
        different_account.account_id = "other-account".into();
        assert!(!joined_predecessor(
            &retired,
            &next,
            &different_account,
            true,
            true
        ));
    }

    #[test]
    fn pending_owned_work_blocks_successor_archive_without_dropping_origin() {
        let mut state = State {
            retiring_context: Some(context(2)),
            pending: Some(Pending {
                serial: 44,
                context: context(2),
                creation: None,
            }),
            ..State::default()
        };
        assert!(!archive_joined_cleanup(&mut state, &context(3)));
        assert_eq!(state.retiring_context, Some(context(2)));
        assert!(state.retired_cleanup.is_empty());
        assert!(state.pending.is_some());
    }
}
