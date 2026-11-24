//! Main-shell owner for application folders. Subscribe even when Files is hidden.
pub use self::managed_executor::KnownNativeRoots;
pub use self::managed_registry::{LocalReview, PendingApproval};
pub(crate) use self::managed_state::PeerCandidate;
pub(super) use self::managed_state::PeerObservedRun;
pub use self::managed_state::{Action, Attachment, PeerAction, PeerOutcome, State};
#[cfg(test)]
pub(crate) use self::managed_state::{
    CompletedPair, Completion, LocalRunReport, PeerResult, Snapshot, Ticket,
};
pub use super::Context;
use centeral::service::ManagedSyncController;
use iced::{Subscription, Task};
use std::time::Duration;

#[path = "managed_executor.rs"]
mod managed_executor;
#[path = "managed_registry.rs"]
mod managed_registry;
#[path = "managed_state.rs"]
mod managed_state;
#[path = "managed_store.rs"]
mod managed_store;
#[path = "managed_transport.rs"]
mod managed_transport;

#[derive(Clone, Debug)]
pub enum Message {
    Run(Box<Action>),
    Finished(Box<managed_state::Completion>),
    Tick,
}

struct Owner {
    context: Context,
    instance: String,
    controller: ManagedSyncController,
}
#[derive(Default)]
pub struct Runtime {
    state: State,
    owner: Option<Owner>,
    rejected_context: Option<Context>,
    next_row: usize,
    peer_cancel: Option<(managed_state::Ticket, tokio::sync::watch::Sender<bool>)>,
}
impl Runtime {
    #[cfg(test)]
    pub(crate) fn fixture_state(state: State) -> Self {
        Self {
            state,
            ..Self::default()
        }
    }
}
impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedFolders")
            .field("state", &self.state)
            .field("has_owner", &self.owner.is_some())
            .finish()
    }
}

pub fn state(runtime: &Runtime) -> &State {
    &runtime.state
}
pub fn is_quiescent(runtime: &Runtime) -> bool {
    runtime.state.is_quiescent()
}
pub fn data_is_quiescent(runtime: &Runtime) -> bool {
    runtime.state.data_is_quiescent()
}
pub fn observe_completed_connections(
    runtime: &mut Runtime,
    context: &Context,
    records: &[centeral_sdk::protocol::ConnectionMetricRecord],
    started: std::time::Instant,
) {
    if runtime
        .state
        .observe_completed_connections(context, records, started)
    {
        cancel_peer(runtime);
    }
}
pub fn hide_peer(runtime: &mut Runtime) {
    cancel_peer(runtime);
    runtime.state.hide_peer();
}
pub fn shutdown_error(runtime: &Runtime) -> Option<&str> {
    runtime.state.shutdown_error()
}
pub fn hold_application(runtime: &mut Runtime, app: &str) -> bool {
    if runtime.peer_cancel.as_ref().is_some_and(|(ticket, _)| matches!(&ticket.action, Action::Peer(action) if action.attachment().application_id == app)) { cancel_peer(runtime); }
    runtime.state.hold_application(app)
}
pub fn can_remove_application(runtime: &Runtime, app: &str) -> bool {
    runtime.state.can_remove_application(app)
}

pub fn reserved_roots(runtime: &Runtime) -> Result<Vec<centeralsync_core::RootSnapshot>, String> {
    let context = runtime
        .state
        .context()
        .ok_or("Managed folder account is unavailable")?;
    let registry = managed_registry::Registry::open(&context.config_dir)?;
    let data = registry.load()?;
    let mut roots = Vec::new();
    for saved in data
        .records
        .iter()
        .filter(|r| !r.view.stopped)
        .map(|r| &r.root)
        .chain(data.approvals.iter().map(|p| &p.review.root))
    {
        let proof = centeralsync_core::RootProof::open_existing(saved.selected_path())
            .map_err(|e| e.to_string())?;
        proof.verify_snapshot(saved).map_err(|e| e.to_string())?;
        roots.push(saved.clone());
    }
    Ok(roots)
}

fn cancel_peer(runtime: &Runtime) {
    if let Some((_, cancel)) = &runtime.peer_cancel {
        cancel.send_replace(true);
    }
}

pub fn set_context(
    runtime: &mut Runtime,
    next: Option<(Context, ManagedSyncController)>,
) -> Task<Message> {
    if runtime.state.context() != next.as_ref().map(|(context, _)| context) {
        cancel_peer(runtime);
    }
    let Some((context, controller)) = next else {
        runtime.state.set_context(None);
        runtime.owner = None;
        return Task::none();
    };
    if runtime.rejected_context.as_ref() == Some(&context) {
        return Task::none();
    }
    let instance = match controller.provider_instance() {
        Ok(instance) => instance,
        Err(_) => {
            cancel_peer(runtime);
            runtime.state.set_context(None);
            runtime.state.report_error(
                "The managed Provider owner is unavailable; no job was started.".into(),
            );
            runtime.owner = None;
            return Task::none();
        }
    };
    if let Some(owner) = &runtime.owner {
        if owner.context == context && owner.instance == instance {
            return Task::none();
        }
        if owner.context == context {
            // Same caller generation cannot identify a different native runtime.
            // Do not relabel an old completion with the replacement controller.
            cancel_peer(runtime);
            runtime.rejected_context = Some(context);
            runtime.state.set_context(None);
            runtime.owner = None;
            runtime.state.report_error(
                "Provider identity changed without a new shell generation; managed work is paused."
                    .into(),
            );
            return Task::none();
        }
    }
    runtime.rejected_context = None;
    runtime.state.set_context(Some(context.clone()));
    runtime.owner = Some(Owner {
        context,
        instance,
        controller,
    });
    if runtime.state.data_is_quiescent() {
        Task::done(Message::Tick)
    } else {
        Task::none()
    }
}

pub fn subscription(runtime: &Runtime) -> Subscription<Message> {
    if runtime.state.context().is_some() {
        iced::time::every(Duration::from_secs(30)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    }
}

/// Call with the native Files owner's fresh active+pending root snapshot and
/// shared admission status. Native work is likewise blocked while this is busy.
pub fn update(
    runtime: &mut Runtime,
    message: Message,
    native_quiescent: bool,
    roots: KnownNativeRoots,
) -> Task<Message> {
    // A native load, poll or picker temporarily withholds its ownership snapshot.
    // Its normal completion resumes bootstrap; waiting is not an inventory failure.
    if native_quiescent && let KnownNativeRoots::Unavailable(error) = &roots {
        runtime.state.report_error(format!(
            "Native folder ownership could not be read: {error}"
        ));
    }
    match message {
        Message::Finished(mut completion) => {
            if let Some((_, cancel)) = runtime
                .peer_cancel
                .as_ref()
                .filter(|(ticket, _)| ticket == &completion.ticket)
            {
                // A data action/hide may signal after the future returned but
                // before its UI receipt is consumed. Do not revive that report.
                if *cancel.borrow() {
                    completion.peer = Some(managed_state::PeerResult::Cancelled);
                }
                runtime.peer_cancel = None;
            }
            let retiring = runtime.state.context() != Some(&completion.ticket.context);
            if let Some(ticket) = runtime.state.finish(*completion) {
                cancel_peer(runtime);
                return dispatch(runtime, ticket, roots);
            }
            if runtime.state.peer_attachment().is_none() {
                cancel_peer(runtime);
            }
            if retiring && runtime.state.context().is_some() && native_quiescent {
                return Task::done(Message::Tick);
            }
            Task::none()
        }
        Message::Run(action) => {
            let action = *action;
            if let Action::Peer(
                control @ (PeerAction::Toggle(_)
                | PeerAction::Select { .. }
                | PeerAction::Details { .. }),
            ) = &action
            {
                if !runtime.state.peer_control(control) {
                    return Task::none();
                }
                if !matches!(control, PeerAction::Details { .. }) {
                    cancel_peer(runtime);
                }
                // Opening the disclosure reads the existing inventory once. It
                // never checks a peer or queues a deferred retry behind other work.
                if native_quiescent
                    && matches!(control, PeerAction::Toggle(_))
                    && let Some(inventory) = runtime.state.peer_inventory(control.attachment())
                    && let Some(ticket) = runtime.state.admit(Action::Peer(inventory))
                {
                    return dispatch(runtime, ticket, roots);
                }
                return Task::none();
            }
            if let Action::Peer(_) = &action {
                return match runtime.state.admit(action) {
                    Some(ticket) => dispatch(runtime, ticket, roots),
                    None => Task::none(),
                };
            }
            // Observations never gate a local data action. Retire the original
            // query concurrently, retaining its separate completion barrier.
            if !matches!(action, Action::Refresh) {
                cancel_peer(runtime);
            }
            if let Action::AcknowledgeDrain(row) = &action {
                runtime.state.acknowledge_deferred(row);
                return Task::none();
            }
            if runtime.state.pending().is_some() {
                runtime.state.request_drain(action);
                return Task::none();
            }
            if !native_quiescent {
                runtime.state.report_error("Another folder operation is still finishing. Retry this action when it closes.".into());
                return Task::none();
            }
            if runtime.state.deferred().is_some()
                && matches!(&action, Action::Pause(_) | Action::Stop(_))
            {
                return match runtime.state.confirm_deferred(action) {
                    Some(ticket) => dispatch(runtime, ticket, roots),
                    None => Task::none(),
                };
            }
            match runtime.state.admit(action) {
                Some(ticket) => dispatch(runtime, ticket, roots),
                None => Task::none(),
            }
        }
        Message::Tick => {
            if !native_quiescent || !runtime.state.data_is_quiescent() {
                return Task::none();
            }
            let available = runtime
                .state
                .attachments()
                .iter()
                .filter(|row| runtime.state.can_auto_sync(row))
                .cloned()
                .collect::<Vec<_>>();
            let action = if available.is_empty() {
                Action::Refresh
            } else {
                let row = available[runtime.next_row % available.len()].clone();
                runtime.next_row = runtime.next_row.wrapping_add(1);
                Action::Sync(row)
            };
            match runtime.state.admit(action) {
                Some(ticket) => {
                    if !matches!(ticket.action, Action::Refresh) {
                        cancel_peer(runtime);
                    }
                    dispatch(runtime, ticket, roots)
                }
                None => Task::none(),
            }
        }
    }
}

fn dispatch(
    runtime: &mut Runtime,
    ticket: managed_state::Ticket,
    roots: KnownNativeRoots,
) -> Task<Message> {
    let Some(owner) = runtime
        .owner
        .as_ref()
        .filter(|owner| owner.context == ticket.context)
    else {
        return Task::done(Message::Finished(Box::new(managed_state::Completion {
            peer: None,
            ticket,
            operation: Err("Managed owner changed before dispatch; no job was started".into()),
            snapshot: Err("Refresh the managed Provider owner".into()),
        })));
    };
    if matches!(&ticket.action, Action::Peer(_)) {
        let (cancel, cancellation) = tokio::sync::watch::channel(false);
        let controller = owner.controller.clone();
        runtime.peer_cancel = Some((ticket.clone(), cancel));
        return Task::perform(
            managed_executor::execute_peer(controller, ticket, cancellation),
            |completion| Message::Finished(Box::new(completion)),
        );
    }
    Task::perform(
        managed_executor::execute(owner.controller.clone(), ticket, roots),
        |completion| Message::Finished(Box::new(completion)),
    )
}

#[cfg(test)]
#[path = "managed_busy_tests.rs"]
mod busy_tests;

#[cfg(test)]
#[path = "managed_caller_exit_tests.rs"]
mod caller_exit_tests;
