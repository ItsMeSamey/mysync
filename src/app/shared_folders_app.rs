//! Bind the Files presentation to one retained account/Provider owner.
//!
//! The owner, not an iced Task or a displayed availability flag, retains reviews,
//! sessions, destination workers and the original ServiceRuntime until joined.
use super::{FilesPane, Message as AppMessage, Screen, State, Tab, features, semantics};
use centeral_sdk::app_unregister::AppRegistrationBinding;
use features::{shared_folders as ui, shared_folders_requester as requester};
use iced::widget::{container, text};
use iced::{Element, Task};
use iced_winit::accessibility::OpaqueId;
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Owner {
    current: Option<Session>,
    last_closure: Option<Arc<requester::Closure>>,
    shutdown_error: Option<String>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(owner) = &self.current {
            // Fallback only: the retained controller still owns its cleanup.
            // Normal retirement below waits for the actual joined outcome.
            owner.controller.request_stop();
        }
    }
}

impl std::fmt::Debug for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedFoldersOwner")
            .field("attached", &self.current.is_some())
            .field("closure_retained", &self.last_closure.is_some())
            .field(
                "retiring",
                &self.current.as_ref().is_some_and(|owner| owner.retiring),
            )
            .field("cleanup_error", &self.shutdown_error.is_some())
            .finish()
    }
}

struct Session {
    context: features::Context,
    scope: ui::Scope,
    controller: Arc<requester::Controller>,
    presentation: ui::State,
    observation: Option<OpaqueId>,
    joining: Option<OpaqueId>,
    retiring: bool,
    closure: Option<Arc<requester::Closure>>,
    registration_refresh: Option<AppRegistrationBinding>,
}

#[derive(Clone)]
pub(crate) enum Message {
    Ui(Box<ui::Message>),
    Observed {
        scope: ui::Scope,
        request: OpaqueId,
        projection: Box<ui::Projection>,
    },
    Joined {
        scope: ui::Scope,
        request: OpaqueId,
        closure: Arc<requester::Closure>,
    },
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ui(_) => "SharedFolders::Ui",
            Self::Observed { .. } => "SharedFolders::Observed",
            Self::Joined { .. } => "SharedFolders::Joined",
        })
    }
}

impl Message {
    pub(super) fn is_completion(&self) -> bool {
        matches!(self, Self::Observed { .. } | Self::Joined { .. })
    }
}

fn active_account(state: &State) -> bool {
    super::snapshot_context_active(state)
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
}

fn scope_matches_account(state: &State, scope: &ui::Scope) -> bool {
    scope.account_id == state.public_key && scope.generation == state.feature_generation
}

pub(super) fn visible(state: &State) -> bool {
    matches!(state.screen, Screen::Dashboard)
        && state.tab == Tab::Files
        && state.files_pane == FilesPane::SharedFolders
        && state.modal.is_none()
        && !state.navigation_open
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
}

pub(super) fn available(state: &State) -> bool {
    if !active_account(state) {
        return false;
    }
    // This is only the existing no-IO renderer seam, never a production owner.
    #[cfg(test)]
    if let Some(fixture) = &state.shared_folders_fixture {
        return scope_matches_account(state, &fixture.projection().scope);
    }
    state.shared_folders.current.as_ref().is_some_and(|owner| {
        !owner.retiring
            && state.service_runtime.is_some()
            && state.feature_context.as_ref() == Some(&owner.context)
            && scope_matches_account(state, &owner.scope)
            && owner.presentation.projection().scope == owner.scope
    })
}

pub(super) fn controls_current(state: &State) -> bool {
    visible(state) && available(state)
}

fn presentation(state: &State) -> Option<&ui::State> {
    #[cfg(test)]
    if let Some(fixture) = &state.shared_folders_fixture {
        return Some(fixture);
    }
    state
        .shared_folders
        .current
        .as_ref()
        .map(|owner| &owner.presentation)
}

pub(super) fn bind(state: &mut State, context: features::Context) -> Task<AppMessage> {
    bind_registration(state, context, None)
}

fn bind_registration(
    state: &mut State,
    context: features::Context,
    registration: Option<AppRegistrationBinding>,
) -> Task<AppMessage> {
    if !active_account(state)
        || state.feature_context.as_ref() != Some(&context)
        || context.account_id != state.public_key
        || context.generation != state.feature_generation
    {
        return Task::none();
    }
    if let Some(owner) = &state.shared_folders.current {
        return if owner.context == context {
            Task::none()
        } else {
            // An old owner must close before a successor can be attached.
            retire(state)
        };
    }
    let Some(runtime) = state.service_runtime.as_ref() else {
        return Task::none();
    };
    let recovering = registration.is_some();
    let controller = match registration {
        Some(registration) => {
            requester::Controller::attach_registered(context.clone(), runtime.clone(), registration)
        }
        None => requester::Controller::attach(context.clone(), runtime.clone()),
    };
    let scope = controller.scope();
    let projection = controller.snapshot();
    let valid = scope_matches_account(state, &scope) && projection.scope == scope;
    state.shared_folders.shutdown_error = None;
    if !recovering {
        state.shared_folders.last_closure = None;
    }
    state.shared_folders.current = Some(Session {
        context,
        scope,
        controller,
        presentation: ui::State::new(projection),
        observation: None,
        joining: None,
        retiring: false,
        closure: None,
        registration_refresh: None,
    });
    if !valid {
        state.shared_folders.shutdown_error =
            Some("Shared folders could not open for this account.".into());
        return retire(state);
    }
    observe(state)
}

fn observe(state: &mut State) -> Task<AppMessage> {
    let Some(owner) = &mut state.shared_folders.current else {
        return Task::none();
    };
    if owner.retiring || owner.observation.is_some() {
        return Task::none();
    }
    let request = OpaqueId::new();
    owner.observation = Some(request);
    let scope = owner.scope.clone();
    let after = owner.presentation.projection().revision;
    let controller = owner.controller.clone();
    Task::perform(
        async move { controller.observe(after).await },
        move |projection| {
            AppMessage::SharedFolders(Message::Observed {
                scope: scope.clone(),
                request,
                projection: Box::new(projection),
            })
        },
    )
}

fn join(state: &mut State) -> Task<AppMessage> {
    let Some(owner) = &mut state.shared_folders.current else {
        return Task::none();
    };
    if owner.joining.is_some() {
        return Task::none();
    }
    let request = OpaqueId::new();
    owner.joining = Some(request);
    owner.closure = None;
    let scope = owner.scope.clone();
    let controller = owner.controller.clone();
    Task::perform(
        async move { Arc::new(controller.join().await) },
        move |closure| {
            AppMessage::SharedFolders(Message::Joined {
                scope: scope.clone(),
                request,
                closure,
            })
        },
    )
}

fn retirement_ready(
    retiring: bool,
    observing: bool,
    joining: bool,
    closure: Option<&requester::Closure>,
) -> bool {
    retiring
        && !observing
        && !joining
        && closure.is_some_and(requester::Closure::can_release_current_owner)
}

fn refresh_closure_ready(
    retiring: bool,
    observing: bool,
    joining: bool,
    closure: Option<&requester::Closure>,
) -> bool {
    retirement_ready(retiring, observing, joining, closure)
        && closure.is_some_and(|closed| {
            closed.fully_closed() && closed.errors.is_empty() && closed.retained_recovery.is_none()
        })
}

fn release_closed(state: &mut State) -> Option<(features::Context, AppRegistrationBinding)> {
    let closed = state.shared_folders.current.as_ref().is_some_and(|owner| {
        retirement_ready(
            owner.retiring,
            owner.observation.is_some(),
            owner.joining.is_some(),
            owner.closure.as_deref(),
        )
    });
    if closed {
        let owner = state
            .shared_folders
            .current
            .take()
            .expect("checked original owner");
        let recover = refresh_closure_ready(
            owner.retiring,
            owner.observation.is_some(),
            owner.joining.is_some(),
            owner.closure.as_deref(),
        );
        let registration = owner.registration_refresh.filter(|_| recover);
        state.shared_folders.last_closure = owner.closure;
        // Current workers/replies and the shell observation must all return.
        // Historical recovery evidence stays in the durable journal and this
        // retained closure; it is not a live worker or renewed root authority.
        return registration.map(|registration| (owner.context, registration));
    }
    None
}

fn begin_registration_refresh(state: &mut State) -> Task<AppMessage> {
    if !active_account(state) {
        return Task::none();
    }
    let Some(owner) = state.shared_folders.current.as_mut() else {
        return Task::none();
    };
    if owner.retiring
        || state.feature_context.as_ref() != Some(&owner.context)
        || owner.scope.account_id != state.public_key
        || owner.scope.generation != state.feature_generation
    {
        return Task::none();
    }
    let Some(registration) = owner.controller.take_registration_refresh() else {
        return Task::none();
    };
    owner.registration_refresh = Some(registration);
    owner.retiring = true;
    // The actor closed admission only after an explicit idle Refresh. The
    // bridge still waits for its real join and the original observation drain.
    join(state)
}

pub(super) fn is_quiescent(state: &State) -> bool {
    state.shared_folders.current.is_none()
}

pub(super) fn shutdown_error(state: &State) -> Option<&str> {
    state.shared_folders.shutdown_error.as_deref()
}

pub(super) fn retire(state: &mut State) -> Task<AppMessage> {
    let Some(owner) = &mut state.shared_folders.current else {
        return Task::none();
    };
    owner.registration_refresh = None;
    owner.retiring = true;
    // Independent of an observation/iced Task. The same owner wakes observers,
    // closes admission and retains unjoined work; no successor is reconstructed.
    owner.controller.request_stop();
    let latest = owner.controller.snapshot();
    if latest.scope == owner.scope {
        drop(owner.presentation.observe(latest));
    }
    join(state)
}

fn join_in_progress(closure: &requester::Closure) -> bool {
    closure.actor_running && !closure.tasks_joined
}

pub(super) fn update(state: &mut State, message: Message) -> Task<AppMessage> {
    let focus = match message {
        Message::Ui(message) => {
            if !controls_current(state) {
                return Task::none();
            }
            let message = *message;
            #[cfg(test)]
            if state.shared_folders_fixture.is_some() {
                return super::update(state, AppMessage::SharedFoldersFixture(message));
            }
            let owner = state
                .shared_folders
                .current
                .as_mut()
                .expect("checked real owner");
            let (focus, intent) = owner.presentation.update(message);
            let observed = if let Some(intent) = intent {
                if let Err(issue) = owner.controller.dispatch(intent) {
                    // The mapper publishes a newer truthful error/availability
                    // projection; it never leaves a rejected intent pending.
                    tracing::debug!(?issue, "Shared folder action was not admitted");
                }
                let latest = owner.controller.snapshot();
                if latest.scope == owner.scope {
                    owner.presentation.observe(latest)
                } else {
                    Task::none()
                }
            } else {
                Task::none()
            };
            Task::batch([focus, observed])
                .map(|message| AppMessage::SharedFolders(Message::Ui(Box::new(message))))
        }
        Message::Observed {
            scope,
            request,
            projection,
        } => {
            let exposed = visible(state);
            let Some(owner) = &mut state.shared_folders.current else {
                return Task::none();
            };
            if owner.scope != scope || owner.observation != Some(request) {
                return Task::none();
            }
            owner.observation = None;
            let focus = if projection.scope == owner.scope {
                owner.presentation.observe(*projection)
            } else {
                Task::none()
            };
            if exposed && !owner.retiring {
                focus.map(|message| AppMessage::SharedFolders(Message::Ui(Box::new(message))))
            } else {
                // Hidden/retiring completion still settles ownership; its old
                // route must not steal focus from the currently visible pane.
                drop(focus);
                Task::none()
            }
        }
        Message::Joined {
            scope,
            request,
            closure,
        } => {
            let Some(owner) = &mut state.shared_folders.current else {
                return Task::none();
            };
            if owner.scope != scope || owner.joining != Some(request) {
                return Task::none();
            }
            if !closure.acknowledged_review_failures.is_empty() {
                tracing::debug!(
                    count = closure.acknowledged_review_failures.len(),
                    "Cancelled shared-folder review failures retained as history"
                );
            }
            owner.joining = None;
            state.shared_folders.shutdown_error = if join_in_progress(&closure) {
                closure.errors.first().cloned()
            } else if closure.can_release_current_owner()
                && !closure.deferred_notifications.is_empty()
            {
                Some("Shared folders stopped locally. Notification recovery is saved for this account.".into())
            } else if closure.can_release_current_owner() && closure.retained_recovery.is_some() {
                Some(
                    "Cleanup is still pending. Recovery information is saved for this account."
                        .into(),
                )
            } else if !closure.fully_closed() {
                Some("Shared folders could not finish closing. Keep Centeral open.".into())
            } else if !closure.errors.is_empty() {
                Some("Some shared-folder operations stopped with an error.".into())
            } else {
                None
            };
            owner.closure = Some(closure);
            Task::none()
        }
    };
    let refresh_join = begin_registration_refresh(state);
    let refresh = release_closed(state);
    let rebound = refresh.map_or_else(Task::none, |(context, registration)| {
        bind_registration(state, context, Some(registration))
    });
    // Continue waiting on the same retained actor even when its cleanup error
    // is visible. Terminal unresolved ownership
    // remains retained: repeated joins cannot retry a cached actor failure.
    let still_joining = state.shared_folders.current.as_ref().is_some_and(|owner| {
        owner.retiring
            && owner.joining.is_none()
            && owner
                .closure
                .as_ref()
                .is_some_and(|closure| join_in_progress(closure))
    });
    let completion = if still_joining {
        join(state)
    } else {
        Task::none()
    };
    Task::batch([
        focus,
        refresh_join,
        completion,
        rebound,
        observe(state),
        super::continue_feature_retirement(state),
    ])
}

pub(super) fn semantic_revision(state: &State) -> Option<OpaqueId> {
    presentation(state).map(ui::State::semantic_revision)
}

pub(super) fn resolve_semantic(state: &State, target: ui::SemanticTarget) -> Option<Message> {
    controls_current(state).then_some(())?;
    presentation(state)?
        .resolve(target)
        .map(|message| Message::Ui(Box::new(message)))
}

pub(super) fn dismiss(state: &mut State) -> Task<AppMessage> {
    if !controls_current(state) {
        return Task::none();
    }
    presentation(state)
        .and_then(ui::State::dismiss)
        .map_or_else(Task::none, |message| {
            update(state, Message::Ui(Box::new(message)))
        })
}

pub(super) fn keyboard_focus_scope(state: &State) -> Option<iced::widget::Id> {
    visible(state).then_some(())?;
    presentation(state)?.keyboard_focus_scope()
}

pub(super) fn page(state: &State, down: bool) -> Task<AppMessage> {
    if !visible(state) {
        return Task::none();
    }
    presentation(state).map_or_else(Task::none, |ui| {
        ui.page(down)
            .map(|message| AppMessage::SharedFolders(Message::Ui(Box::new(message))))
    })
}

pub(super) fn view(state: &State) -> Element<'_, AppMessage> {
    let Some(presentation) = presentation(state) else {
        return container(text("Shared folders are unavailable.")).into();
    };
    let enabled = controls_current(state);
    ui::view(presentation, &state.accessibility, move |target| {
        enabled.then_some(semantics::Target::SharedFolders(target))
    })
    .map(|message| AppMessage::SharedFolders(Message::Ui(Box::new(message))))
}

#[cfg(test)]
pub(super) fn assert_retained_recovery_release_contract() {
    let mut closure = requester::Closure {
        actor_running: false,
        tasks_joined: true,
        local_io_joined: true,
        sessions_settled: true,
        cleanup_pending: true,
        retained_recovery: None,
        deferred_notifications: Vec::new(),
        acknowledged_review_failures: Vec::new(),
        errors: Vec::new(),
    };
    assert!(
        !retirement_ready(true, false, false, Some(&closure)),
        "generic pending debt cannot release an original owner"
    );
    closure.retained_recovery = Some(std::path::PathBuf::from("/original/operations.json"));
    assert!(
        retirement_ready(true, false, false, Some(&closure)),
        "persisted historical recovery cannot trap ordinary Close after current joins"
    );
    assert!(
        !closure.fully_closed(),
        "release must not claim historical storage retirement"
    );
    assert!(
        !refresh_closure_ready(true, false, false, Some(&closure)),
        "debt never creates a fresh owner"
    );
    let mut clean = closure.clone();
    clean.cleanup_pending = false;
    clean.retained_recovery = None;
    assert!(refresh_closure_ready(true, false, false, Some(&clean)));
    clean
        .acknowledged_review_failures
        .push(requester::AcknowledgedReviewFailure {
            review: OpaqueId::new(),
            share: ui::ShareKey {
                export_id: "cancelled-review".into(),
                revision: 1,
                account_id: "a".repeat(64),
                device_id: "b".repeat(64),
                app_id: "centeral.shared-folders".into(),
                resource: centeral_sdk::protocol::ResourceKey {
                    app_id: "centeral.shared-folders".into(),
                    resource_id: "folder".into(),
                },
                public_key: "c".repeat(64),
            },
            error: "The shared folder is unavailable".into(),
        });
    assert!(
        refresh_closure_ready(true, false, false, Some(&clean)),
        "acknowledged operation history must not block an otherwise clean registration handoff"
    );
    assert!(!refresh_closure_ready(true, true, false, Some(&clean)));
    assert!(!refresh_closure_ready(true, false, true, Some(&clean)));
    clean.errors.push("original cleanup uncertain".into());
    assert!(!refresh_closure_ready(true, false, false, Some(&clean)));
    assert_refresh_owner_release_and_late_completions();
    assert!(!retirement_ready(false, false, false, Some(&closure)));
    assert!(
        !retirement_ready(true, true, false, Some(&closure)),
        "observe task remains owned"
    );
    assert!(
        !retirement_ready(true, false, true, Some(&closure)),
        "join task remains owned"
    );
    closure.local_io_joined = false;
    assert!(!retirement_ready(true, false, false, Some(&closure)));
    closure.local_io_joined = true;
    closure.sessions_settled = false;
    assert!(!retirement_ready(true, false, false, Some(&closure)));
    closure.sessions_settled = true;
    closure.tasks_joined = false;
    assert!(
        !retirement_ready(true, false, false, Some(&closure)),
        "panicked or unjoined actor remains held"
    );
}

#[cfg(test)]
fn assert_refresh_owner_release_and_late_completions() {
    use centeral_sdk::protocol::AppRecord;
    let context = features::Context {
        account_id: "a".repeat(64),
        generation: 7,
        endpoint: centeral_sdk::Endpoint {
            port: 1,
            token: "b".repeat(64),
        },
        config_dir: "/owned/registration-refresh-test".into(),
    };
    let registration = AppRegistrationBinding {
        account_public_key: context.account_id.clone(),
        provider_instance: "c".repeat(32),
        app: AppRecord {
            id: "centeral.shared-folders".into(),
            display_name: "Shared folders".into(),
            protocols: Vec::new(),
        },
        registration_revision: "revision2".into(),
    };
    let projection = ui::Projection {
        scope: ui::Scope {
            controller: OpaqueId::new(),
            account_id: context.account_id.clone(),
            generation: context.generation,
        },
        revision: 1,
        catalog: ui::CatalogState::Ready,
        own: Vec::new(),
        available: Vec::new(),
        addition_recovery: Vec::new(),
        pending_notifications: 0,
        choose_available: true,
        refresh_available: true,
        screen: ui::Screen::Overview,
    };
    let (controller, _) = requester::tests::controller(projection.clone());
    let mut state = super::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.public_key = context.account_id.clone();
    state.snapshot.local_public_key = context.account_id.clone();
    state.snapshot_loaded = true;
    state.feature_generation = context.generation;
    state.feature_context = Some(context.clone());
    let old_scope = projection.scope.clone();
    let observation = OpaqueId::new();
    let joined = OpaqueId::new();
    let clean = Arc::new(requester::Closure {
        actor_running: false,
        tasks_joined: true,
        local_io_joined: true,
        sessions_settled: true,
        cleanup_pending: false,
        retained_recovery: None,
        deferred_notifications: Vec::new(),
        acknowledged_review_failures: Vec::new(),
        errors: Vec::new(),
    });
    state.shared_folders.current = Some(Session {
        context: context.clone(),
        scope: old_scope.clone(),
        controller,
        presentation: ui::State::new(projection.clone()),
        observation: Some(observation),
        joining: Some(joined),
        retiring: true,
        closure: Some(clean.clone()),
        registration_refresh: Some(registration.clone()),
    });
    assert!(release_closed(&mut state).is_none());
    let owner = state.shared_folders.current.as_mut().unwrap();
    owner.joining = None;
    assert!(
        release_closed(&mut state).is_none(),
        "joined actor cannot bypass original observer drain"
    );
    state.shared_folders.current.as_mut().unwrap().observation = None;
    let (original_context, expected) = release_closed(&mut state).expect("clean original handoff");
    assert_eq!(original_context, context);
    assert_eq!(expected, registration);
    assert!(state.shared_folders.current.is_none());
    assert!(
        release_closed(&mut state).is_none(),
        "one successor ticket only"
    );
    // A later account boundary refuses the ticket before acquiring a controller.
    state.logging_out = true;
    drop(bind_registration(
        &mut state,
        context.clone(),
        Some(expected),
    ));
    assert!(state.shared_folders.current.is_none());
    state.logging_out = false;
    // Drive the same event seam used after an explicit actor Refresh. The pure
    // bridge test has no ServiceRuntime, so release cannot fabricate a successor;
    // actual read-only acquisition is exercised by the retained Provider fixture.
    let (ticketed, _commands) = requester::tests::controller_for_registration_refresh(
        projection.clone(),
        registration.clone(),
    );
    let pending_observation = OpaqueId::new();
    state.shared_folders.current = Some(Session {
        context: context.clone(),
        scope: old_scope.clone(),
        controller: ticketed.clone(),
        presentation: ui::State::new(projection.clone()),
        observation: Some(pending_observation),
        joining: None,
        retiring: false,
        closure: None,
        registration_refresh: None,
    });
    drop(begin_registration_refresh(&mut state));
    let retiring = state.shared_folders.current.as_ref().unwrap();
    assert!(retiring.retiring);
    assert_eq!(retiring.registration_refresh, Some(registration));
    let original_join = retiring
        .joining
        .expect("actual bridge owns the original join task");
    drop(update(
        &mut state,
        Message::Joined {
            scope: old_scope.clone(),
            request: original_join,
            closure: clean.clone(),
        },
    ));
    assert!(
        state.shared_folders.current.is_some(),
        "Joined cannot bypass the in-flight observer"
    );
    drop(update(
        &mut state,
        Message::Observed {
            scope: old_scope.clone(),
            request: pending_observation,
            projection: Box::new(ticketed.snapshot()),
        },
    ));
    assert!(
        state.shared_folders.current.is_none(),
        "clean owner releases only after both completions"
    );
    assert!(
        state
            .shared_folders
            .last_closure
            .as_ref()
            .unwrap()
            .fully_closed()
    );
    let mut successor = projection;
    successor.scope.controller = OpaqueId::new();
    let new_scope = successor.scope.clone();
    let (controller, _) = requester::tests::controller(successor.clone());
    let new_observation = OpaqueId::new();
    state.shared_folders.current = Some(Session {
        context,
        scope: new_scope.clone(),
        controller,
        presentation: ui::State::new(successor),
        observation: Some(new_observation),
        joining: None,
        retiring: false,
        closure: None,
        registration_refresh: None,
    });
    drop(update(
        &mut state,
        Message::Joined {
            scope: old_scope.clone(),
            request: joined,
            closure: clean,
        },
    ));
    let mut stale = state
        .shared_folders
        .current
        .as_ref()
        .unwrap()
        .controller
        .snapshot();
    stale.scope = old_scope.clone();
    drop(update(
        &mut state,
        Message::Observed {
            scope: old_scope,
            request: observation,
            projection: Box::new(stale),
        },
    ));
    let current = state.shared_folders.current.as_ref().unwrap();
    assert_eq!(current.scope, new_scope);
    assert_eq!(current.observation, Some(new_observation));
    assert!(
        !current.retiring && current.closure.is_none() && current.registration_refresh.is_none()
    );
    // Drive actual Joined events: a visible failure must not cancel polling of
    // the same retained actor, while a missing/panicked actor is not progress.
    let original_controller = current.controller.clone();
    let waiting_join = OpaqueId::new();
    let owner = state.shared_folders.current.as_mut().unwrap();
    owner.retiring = true;
    owner.observation = None;
    owner.joining = Some(waiting_join);
    let pending_error = "Shared-folder host cleanup is still pending: the operation is unavailable. Keep Centeral open.";
    let waiting = Arc::new(requester::Closure {
        actor_running: true,
        cleanup_pending: true,
        errors: vec![pending_error.into()],
        ..requester::Closure::default()
    });
    drop(update(
        &mut state,
        Message::Joined {
            scope: new_scope.clone(),
            request: waiting_join,
            closure: waiting,
        },
    ));
    let owner = state.shared_folders.current.as_ref().unwrap();
    assert!(Arc::ptr_eq(&owner.controller, &original_controller));
    let next_join = owner
        .joining
        .expect("visible cleanup failure still schedules the original join");
    assert_ne!(next_join, waiting_join);
    assert_eq!(
        state.shared_folders.shutdown_error.as_deref(),
        Some(pending_error)
    );
    let unresolved = Arc::new(requester::Closure {
        cleanup_pending: true,
        errors: vec!["Original Shared folders owner is unavailable.".into()],
        ..requester::Closure::default()
    });
    drop(update(
        &mut state,
        Message::Joined {
            scope: new_scope,
            request: next_join,
            closure: unresolved,
        },
    ));
    let owner = state.shared_folders.current.as_ref().unwrap();
    assert!(Arc::ptr_eq(&owner.controller, &original_controller));
    assert!(
        owner.joining.is_none(),
        "terminal unresolved ownership must not loop as progress"
    );
    assert!(!owner.closure.as_ref().unwrap().can_release_current_owner());
    // Avoid spawning cleanup in this no-runtime bridge seam; real joins are
    // exercised by the existing retained Controller fixture.
    state.shared_folders.current.take();
}

#[cfg(test)]
pub(super) fn render_fixture_cleanup_error(state: &mut State, error: Option<&str>) {
    state.shared_folders.shutdown_error = error.map(str::to_owned);
}
