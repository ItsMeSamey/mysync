//! App-owned sync admission and lifecycle; ordinary integrations never receive this authority.
use super::{FilesPane, Message, NetworkPane, Screen, State, Tab, features};
use centeral_sdk::app_unregister::{
    AppRegistrationBinding, AppUnregisterClosureBasis, AppUnregisterOperationRecord,
    AppUnregisterOutcome,
};
use centeral_sdk::protocol::AppRecord;
use features::{managed, managed_files_view as presentation};
use iced::{Element, Task};
#[path = "managed_folder_picker.rs"]
pub(super) mod folder_picker;
#[path = "managed_app_removal_store.rs"]
mod removal_store;
use removal_store::{Intent, RetirementEvidence, Store};

#[cfg(test)]
#[path = "managed_app_tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
pub(super) fn chooser_failure_render_fixtures() -> [(&'static str, &'static str); 2] {
    folder_picker::render_failures()
}

#[derive(Default, Debug)]
pub(super) struct Owner {
    pub runtime: managed::Runtime,
    pub ui: presentation::UiState,
    removal: Option<Removal>,
    preparation_sequence: u64,
    removal_job_sequence: u64,
    recovery_request: Option<RecoveryRequest>,
    recovery_context: Option<features::Context>,
    scanned_context: Option<features::Context>,
    recovery_remaining: Vec<String>,
    preparation: Option<Preparation>,
    preparation_cancelled: bool,
    prepared: Option<Prepared>,
    removal_store: Option<Store>,
    removal_error: Option<String>,
    parked_for_provider_stop: bool,
    #[cfg(unix)]
    joined_providers: Vec<std::sync::Arc<centeral::service::JoinedAppUnregisterProvider>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    context: features::Context,
    app_id: String,
    started: bool,
    unregistering: bool,
    expected: AppRegistrationBinding,
    intent: Option<Intent>,
    recover_only: bool,
    job_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preparation {
    context: features::Context,
    app: AppRecord,
    sequence: u64,
}
#[derive(Clone, Debug)]
pub struct Prepared {
    request: Preparation,
    binding: AppRegistrationBinding,
    store: Option<Store>,
    recovered: Option<Intent>,
}
#[derive(Clone, Debug)]
pub enum RemovalResult {
    IntentSaved(Intent),
    Terminal(removal_store::TerminalReceipt),
}

pub(super) fn visible(state: &State) -> bool {
    matches!(state.screen, Screen::Dashboard)
        && state.tab == Tab::Files
        && state.files_pane == FilesPane::AppFolders
        && state.modal.is_none()
        && !state.navigation_open
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
}

pub(super) fn controls_current(state: &State) -> bool {
    visible(state)
        && !state.managed_folders.parked_for_provider_stop
        && state.managed_folders.removal.is_none()
        && state.managed_folders.recovery_context.is_none()
        && state.feature_context.as_ref().is_some_and(|context| {
            context.account_id == state.public_key
                && context.generation == state.feature_generation
                && managed::state(&state.managed_folders.runtime).context() == Some(context)
        })
}

fn locally_drained(state: &State) -> bool {
    managed::is_quiescent(&state.managed_folders.runtime)
        && presentation::is_quiescent(&state.managed_folders.ui)
        && features::files::is_quiescent(&state.files)
        && state.managed_folders.preparation.is_none()
        && state.managed_folders.recovery_request.is_none()
        && state
            .managed_folders
            .removal
            .as_ref()
            .is_none_or(|owner| !owner.unregistering)
}

pub(super) fn is_quiescent(state: &State) -> bool {
    locally_drained(state)
        && (state.managed_folders.parked_for_provider_stop
            || (state.managed_folders.recovery_context.is_none()
                && state.managed_folders.recovery_remaining.is_empty()
                && state.managed_folders.removal.is_none()))
}

/// A parked journal is locally quiet, not settled. Final process exit must
/// not discard its only in-memory join proof before durable reconciliation.
pub(super) fn removal_unsettled_for_exit(state: &State) -> bool {
    state.managed_folders.removal.is_some()
        || state.managed_folders.removal_store.is_some()
        || state.managed_folders.recovery_request.is_some()
        || state.managed_folders.recovery_context.is_some()
        || !state.managed_folders.recovery_remaining.is_empty()
        || state.managed_folders.removal_error.is_some()
}

pub(super) fn removal_recovery_account(state: &State) -> Option<&str> {
    state
        .managed_folders
        .removal
        .as_ref()
        .map(|owner| owner.expected.account_public_key.as_str())
        .or_else(|| {
            state
                .managed_folders
                .recovery_context
                .as_ref()
                .map(|context| context.account_id.as_str())
        })
}

fn parent_retiring(state: &State) -> bool {
    state.feature_retirement.is_some() || state.logging_out || state.closing_window.is_some()
}

/// Local worker quiescence permits normal Provider shutdown. The retained
/// durable request remains unresolved and cannot admit another removal.
pub(super) fn park_for_provider_stop(state: &mut State) -> bool {
    if !parent_retiring(state) || !locally_drained(state) {
        return false;
    }
    let durable = state.managed_folders.removal.as_ref().is_some_and(|owner| {
        owner.intent.is_some() && state.managed_folders.removal_store.is_some()
    });
    let history =
        state.managed_folders.removal.is_none() && state.managed_folders.recovery_context.is_some();
    if !durable && !history {
        return false;
    }
    state.managed_folders.parked_for_provider_stop = true;
    if let Some(owner) = &mut state.managed_folders.removal {
        owner.recover_only = true;
    }
    true
}

#[cfg(unix)]
pub(super) fn retain_joined_provider(
    state: &mut State,
    joined: std::sync::Arc<centeral::service::JoinedAppUnregisterProvider>,
) {
    let identity = joined.identity();
    let exact = state.managed_folders.removal.as_ref().is_some_and(|owner| {
        owner.expected.account_public_key == identity.account_public_key()
            && owner.expected.provider_instance == identity.provider_instance()
    });
    let pending_scan = state
        .managed_folders
        .recovery_context
        .as_ref()
        .is_some_and(|context| context.account_id == identity.account_public_key());
    if !(exact || pending_scan) {
        return;
    }
    if state
        .managed_folders
        .joined_providers
        .iter()
        .any(|existing| {
            existing.identity().account_public_key() == identity.account_public_key()
                && existing.identity().provider_instance() == identity.provider_instance()
        })
    {
        return;
    }
    state.managed_folders.joined_providers.push(joined);
}

pub(super) fn blocks_native(state: &State) -> bool {
    !managed::data_is_quiescent(&state.managed_folders.runtime)
        || !presentation::is_quiescent(&state.managed_folders.ui)
        || state.managed_folders.removal.is_some()
        || state.managed_folders.parked_for_provider_stop
        || state.managed_folders.recovery_context.is_some()
        || state.managed_folders.recovery_request.is_some()
        || !state.managed_folders.recovery_remaining.is_empty()
        || state.managed_folders.removal_error.is_some()
}

pub(super) fn shutdown_error(state: &State) -> Option<&str> {
    state
        .managed_folders
        .removal_error
        .as_deref()
        .or_else(|| managed::shutdown_error(&state.managed_folders.runtime))
}

fn resume_context_current(state: &State, context: &features::Context) -> bool {
    state.feature_context.as_ref() == Some(context)
        && state.public_key == context.account_id
        && state.feature_generation == context.generation
        && !parent_retiring(state)
}

pub(super) fn bind(state: &mut State, context: features::Context) -> Task<Message> {
    if !resume_context_current(state, &context) || state.service_runtime.is_none() {
        return Task::none();
    }
    let recovery_account = state
        .managed_folders
        .removal
        .as_ref()
        .map(|owner| owner.expected.account_public_key.as_str())
        .or_else(|| {
            state
                .managed_folders
                .recovery_context
                .as_ref()
                .map(|scope| scope.account_id.as_str())
        });
    if recovery_account.is_some_and(|account| account != context.account_id) {
        return Task::none();
    }
    if state.managed_folders.parked_for_provider_stop {
        if recovery_account.is_none() {
            return Task::none();
        }
        state.managed_folders.parked_for_provider_stop = false;
        state.managed_folders.recovery_context = Some(context.clone());
        state.managed_folders.scanned_context = None;
        state.managed_folders.removal_error = None;
    }
    // Resolve retained history before admitting this account's managed work on
    // a successor. Read-only journal discovery does not require a sync owner.
    if state.managed_folders.removal.is_some()
        || state.managed_folders.recovery_context.is_some()
        || state.managed_folders.scanned_context.as_ref() != Some(&context)
    {
        let removal = advance_removal(state);
        let recovery = advance_recovery(state);
        return Task::batch([removal, recovery]);
    }
    let controller = state
        .service_runtime
        .as_ref()
        .expect("checked Provider owner")
        .managed_sync_controller();
    let task = managed::set_context(
        &mut state.managed_folders.runtime,
        Some((context, controller)),
    )
    .map(Message::Managed);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    task
}

pub(super) fn retire(state: &mut State) -> Task<Message> {
    let task = managed::set_context(&mut state.managed_folders.runtime, None).map(Message::Managed);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    state.managed_folders.prepared = None;
    state.managed_folders.preparation_cancelled = true;
    if let Some(removal) = &mut state.managed_folders.removal {
        removal.recover_only = true;
    }
    let removal = advance_removal(state);
    Task::batch([task, removal])
}

fn native_roots(state: &State) -> managed::KnownNativeRoots {
    match features::files::known_native_roots(&state.files) {
        Ok(roots) => managed::KnownNativeRoots::Available(roots),
        Err(error) => managed::KnownNativeRoots::Unavailable(error),
    }
}

fn dispatch(state: &mut State, message: managed::Message) -> Task<Message> {
    let roots = native_roots(state);
    let native_quiescent = features::files::is_quiescent(&state.files)
        && presentation::is_quiescent(&state.managed_folders.ui);
    let task = managed::update(
        &mut state.managed_folders.runtime,
        message,
        native_quiescent,
        roots,
    )
    .map(Message::Managed);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    task
}

pub(super) fn update(state: &mut State, message: managed::Message) -> Task<Message> {
    // Completions remain admissible after account retirement. New user actions
    // arrive through the presentation reducer; Tick is the global scheduler.
    let task = dispatch(state, message);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    let removal = advance_removal(state);
    Task::batch([task, removal, super::continue_feature_retirement(state)])
}

pub(super) fn after_native(state: &mut State) -> Task<Message> {
    let removal = advance_removal(state);
    let managed = managed::state(&state.managed_folders.runtime);
    let refresh = if state.feature_retirement.is_none()
        && state.closing_window.is_none()
        && !state.logging_out
        && managed.context().is_some()
        && !managed.loaded()
        && managed.data_is_quiescent()
        && features::files::is_quiescent(&state.files)
    {
        dispatch(state, managed::Message::Tick)
    } else {
        Task::none()
    };
    Task::batch([removal, refresh])
}

pub(super) fn update_ui(state: &mut State, message: presentation::Message) -> Task<Message> {
    let completion = matches!(&message, presentation::Message::FolderChosen(_, _));
    if !completion && !controls_current(state) {
        return Task::none();
    }
    let (focus, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        message,
    );
    let effect = handle_effect(state, effect);
    Task::batch([
        focus.map(Message::ManagedUi),
        effect,
        advance_removal(state),
        super::continue_feature_retirement(state),
    ])
}

pub(super) fn dismiss(state: &mut State) -> Task<Message> {
    let (focus, effect) = presentation::dismiss(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    Task::batch([focus.map(Message::ManagedUi), handle_effect(state, effect)])
}

fn handle_effect(state: &mut State, effect: Option<presentation::Effect>) -> Task<Message> {
    match effect {
        Some(presentation::Effect::ReviewAccess(intent)) => {
            let mut groups = state
                .snapshot
                .groups
                .iter()
                .filter(|group| group.id == intent.group_id);
            let Some(group) = groups.next().cloned() else {
                return Task::none();
            };
            if groups.next().is_some() {
                return Task::none();
            }
            super::permissions::prepare_folder(
                state,
                super::permissions::FolderIntent {
                    provider: intent.context,
                    attachment: intent.expected_attachment,
                    request: intent.expected_request,
                    group,
                    share: !intent.revoke,
                },
            )
        }
        Some(presentation::Effect::ChooseFolder(token)) => Task::perform(
            async move {
                let started = std::time::Instant::now();
                eprintln!("Centeral folder picker: started");
                let selected = folder_picker::choose().await;
                let chooser_failed = selected.is_err();
                let result = match selected {
                    Err(failure) => {
                        eprintln!("Centeral folder picker: chooser error={}", failure.category());
                        Err(failure.message().into())
                    }
                    Ok(None) => Ok(None),
                    Ok(Some(path)) => {
                        match tokio::task::spawn_blocking(move || {
                            centeralsync_core::RootProof::open_existing(&path)
                                .map(|root| Some(root.snapshot().clone()))
                                .map_err(|error| {
                                    format!("Centeral could not open or verify the selected folder '{}'. Choose a folder Centeral can access, or cancel. Details: {error}", path.display())
                                })
                        })
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => Err(
                                "The selected folder could not be inspected. Choose it again."
                                    .into(),
                            ),
                        }
                    }
                };
                // Linux preserves typed chooser errors; other platforms retain rfd's
                // neutral None. Never log a path, backend payload or request identity.
                let outcome = match &result {
                    Ok(Some(_)) => "selected",
                    Ok(None) => "no-selection",
                    Err(_) if chooser_failed => "chooser-error",
                    Err(_) => "local-verification-error",
                };
                eprintln!(
                    "Centeral folder picker: completed outcome={outcome} elapsed_ms={}",
                    started.elapsed().as_millis()
                );
                presentation::Message::FolderChosen(token, result)
            },
            Message::ManagedUi,
        ),
        Some(
            presentation::Effect::Run { context, action }
            | presentation::Effect::ConfirmDeferred { context, action },
        ) => {
            if state.feature_context.as_ref() != Some(&context)
                || managed::state(&state.managed_folders.runtime).context() != Some(&context)
                || !visible(state)
            {
                return Task::none();
            }
            dispatch(state, managed::Message::Run(Box::new(action)))
        }
        None => Task::none(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuiltInDestination {
    FolderSync,
    FileSend,
    Tunnels,
    Internet,
}
impl BuiltInDestination {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::FolderSync => "Manage folder sync",
            Self::FileSend => "Manage file sending",
            Self::Tunnels => "Manage tunnels",
            Self::Internet => "Manage internet routing",
        }
    }
}

pub(super) fn built_in_destination(app_id: &str) -> Option<BuiltInDestination> {
    // The network core is platform-gated. Keep its exact package identity
    // available for saved integration navigation on every desktop platform.
    #[cfg(not(feature = "qa-app-id"))]
    const NETWORK_APP_ID: &str = "com.smallthingz.centeral.network";
    #[cfg(feature = "qa-app-id")]
    const NETWORK_APP_ID: &str = "com.smallthingz.centeral.network.qa";
    match app_id {
        centeralsync_core::APP_ID => Some(BuiltInDestination::FolderSync),
        features::TRANSFERS_APP_ID => Some(BuiltInDestination::FileSend),
        features::TUNNELS_APP_ID => Some(BuiltInDestination::Tunnels),
        NETWORK_APP_ID => Some(BuiltInDestination::Internet),
        _ => None,
    }
}

pub(super) fn can_open_application(state: &State, app_id: &str) -> bool {
    super::request_snapshot_current(state)
        && state.tab == Tab::Apps
        && state.modal.is_none()
        && !state.navigation_open
        && state.pending_operation.is_none()
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
        && state.selected_app.as_deref() == Some(app_id)
        && state
            .snapshot
            .apps
            .iter()
            .filter(|app| app.id == app_id)
            .count()
            == 1
        && presentation::is_quiescent(&state.managed_folders.ui)
        && state.feature_context.as_ref().is_some_and(|context| {
            context.account_id == state.public_key
                && context.generation == state.feature_generation
                && (built_in_destination(app_id).is_some()
                    || managed::state(&state.managed_folders.runtime).context() == Some(context))
        })
}

pub(super) fn open_application(state: &mut State, app_id: String) -> Task<Message> {
    if !can_open_application(state, &app_id) {
        return Task::none();
    }
    if let Some(destination) = built_in_destination(&app_id) {
        let (tab, pane) = match destination {
            BuiltInDestination::FolderSync => {
                (Tab::Files, Message::FilesPaneChanged(FilesPane::FolderSync))
            }
            BuiltInDestination::FileSend => {
                (Tab::Files, Message::FilesPaneChanged(FilesPane::Send))
            }
            BuiltInDestination::Tunnels => (
                Tab::Tunnels,
                Message::NetworkPaneChanged(NetworkPane::Tunnels),
            ),
            BuiltInDestination::Internet => (
                Tab::Tunnels,
                Message::NetworkPaneChanged(NetworkPane::Internet),
            ),
        };
        let navigation = super::update_inner(state, Message::TabChanged(tab));
        let pane = super::update_inner(state, pane);
        return Task::batch([navigation, pane]);
    }
    if !presentation::select_application(&mut state.managed_folders.ui, Some(app_id)) {
        return Task::none();
    }
    state.tab = Tab::Files;
    state.files_pane = FilesPane::AppFolders;
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    state.feature_active[0] = true;
    Task::batch([
        super::sync_feature_context(state),
        super::keyboard::focus_if_present("files-pane-apps"),
    ])
}

fn registered_apps_for_presentation(state: &State) -> &[AppRecord] {
    let Some(context) = managed::state(&state.managed_folders.runtime).context() else {
        return &[];
    };
    if state.snapshot_loaded
        && state.snapshot_error.is_none()
        && state.public_key == context.account_id
        && state.snapshot.local_public_key == context.account_id
        && state.feature_context.as_ref() == Some(context)
        && state.feature_generation == context.generation
    {
        &state.snapshot.apps
    } else {
        &[]
    }
}

// Refresh read-only access presentation before native action resolution and after
// each shell update. No endpoint, lease, local folder or grant is changed here.
pub(super) fn reconcile_access(state: &mut State) {
    if !visible(state)
        || !presentation::peer_in_scope(
            &state.managed_folders.ui,
            managed::state(&state.managed_folders.runtime),
        )
    {
        managed::hide_peer(&mut state.managed_folders.runtime);
    }
    let model = managed::state(&state.managed_folders.runtime);
    let context = model.context().cloned();
    let snapshot = context
        .as_ref()
        .filter(|context| {
            state.snapshot_loaded
                && state.snapshot_error.is_none()
                && state.public_key == context.account_id
                && state.snapshot.local_public_key == context.account_id
                && state.feature_context.as_ref() == Some(*context)
                && state.feature_generation == context.generation
                && state.feature_retirement.is_none()
                && !state.logging_out
                && state.closing_window.is_none()
        })
        .map(|context| presentation::FolderAccessSnapshot {
            context,
            groups: &state.snapshot.groups,
            resources: &state.snapshot.resources,
            error: None,
        });
    presentation::reconcile_access(&mut state.managed_folders.ui, model, snapshot);
}

pub(super) fn folder_access_current(
    state: &State,
    intent: &super::permissions::FolderIntent,
) -> bool {
    let model = managed::state(&state.managed_folders.runtime);
    matches!(state.screen, Screen::Dashboard)
        && state.tab == Tab::Files
        && state.files_pane == FilesPane::AppFolders
        && matches!(state.modal, None | Some(super::Modal::ReviewPermission))
        && !state.navigation_open
        && !state.logging_out
        && state.closing_window.is_none()
        && state.feature_retirement.is_none()
        && state.feature_context.as_ref() == Some(&intent.provider)
        && model.context() == Some(&intent.provider)
        && state.public_key == intent.provider.account_id
        && state.feature_generation == intent.provider.generation
        && state.snapshot_loaded
        && state.snapshot_error.is_none()
        && state.snapshot.local_public_key == intent.provider.account_id
        && !state.managed_folders.parked_for_provider_stop
        && state.managed_folders.removal.is_none()
        && state.managed_folders.recovery_context.is_none()
        && !presentation::has_form(&state.managed_folders.ui, model)
        && state
            .snapshot
            .groups
            .iter()
            .filter(|group| group.id == intent.group.id)
            .count()
            == 1
        && state
            .snapshot
            .groups
            .iter()
            .any(|group| group == &intent.group)
        && presentation::access_intent_current(
            &state.managed_folders.ui,
            model,
            &presentation::FolderAccessIntent {
                context: intent.provider.clone(),
                expected_attachment: intent.attachment.clone(),
                expected_request: intent.request.clone(),
                group_id: intent.group.id.clone(),
                revoke: !intent.share,
            },
        )
}

pub(super) fn view(state: &State) -> Element<'_, Message> {
    presentation::view(
        &state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        &state.accessibility,
        registered_apps_for_presentation(state),
    )
    .map(Message::ManagedUi)
}

pub(super) fn prepare_removal(state: &mut State, app_id: String) -> Task<Message> {
    if built_in_destination(&app_id).is_some() {
        return super::validation_error(
            state,
            "Manage this built-in integration from its Files or Network controls.",
        );
    }
    if let Some(removal) = &state.managed_folders.removal {
        return if removal.app_id == app_id {
            retry_removal(state)
        } else {
            Task::none()
        };
    }
    if !can_open_application(state, &app_id) || state.managed_folders.preparation.is_some() {
        return Task::none();
    }
    if !removal_history_ready(state) {
        let recovery = advance_recovery(state);
        state.status = Some((
            "Checking previous integration removals before another review.".into(),
            false,
        ));
        return recovery;
    }
    let Some(sequence) = state.managed_folders.preparation_sequence.checked_add(1) else {
        return super::validation_error(
            state,
            "The integration review sequence is exhausted. Restart Centeral after current work finishes.",
        );
    };
    let context = state
        .feature_context
        .as_ref()
        .expect("can_open_application checked context")
        .clone();
    let app = state
        .snapshot
        .apps
        .iter()
        .find(|app| app.id == app_id)
        .expect("unique current app checked")
        .clone();
    let request = Preparation {
        context,
        app,
        sequence,
    };
    state.managed_folders.preparation_sequence = sequence;
    state.managed_folders.prepared = None;
    state.managed_folders.preparation = Some(request.clone());
    state.managed_folders.preparation_cancelled = false;
    state.pending_operation = Some("Reviewing integration");
    let focus = super::keyboard::focus_if_present(format!(
        "managed-app-removal-review-cancel:{}:{}:{}",
        request.context.account_id, request.context.generation, request.sequence
    ));
    let read = Task::perform(read_preparation(request.clone()), move |result| {
        Message::ManagedAppRemovalPrepared(Box::new((request.clone(), result)))
    });
    Task::batch([read, focus])
}

async fn read_preparation(request: Preparation) -> Result<Prepared, String> {
    let context = request.context.clone();
    let app_id = request.app.id.clone();
    let store = tokio::task::spawn_blocking(move || {
        Store::open(context.config_dir, context.account_id, app_id)
    })
    .await
    .map_err(|_| "Integration removal storage worker stopped".to_owned())??;
    let opened = store.clone();
    let pending = tokio::task::spawn_blocking(move || {
        opened.reconcile()?;
        opened.pending()
    })
    .await
    .map_err(|_| "Integration removal recovery worker stopped".to_owned())??;
    if let Some(intent) = pending {
        return Ok(Prepared {
            request,
            binding: intent.binding.clone(),
            store: Some(store),
            recovered: Some(intent),
        });
    }
    let client = centeral_sdk::Client::connect_to_endpoint(
        request.app.id.clone(),
        request.context.endpoint.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let binding = client
        .app_registration_binding()
        .await
        .map_err(|e| e.to_string())?
        .ok_or("This application is no longer registered. Refresh Apps.")?;
    binding
        .validate_for(&request.app.id)
        .map_err(|e| e.to_string())?;
    if binding.account_public_key != request.context.account_id || binding.app != request.app {
        return Err(
            "This integration changed before review. Refresh Apps and choose Remove again.".into(),
        );
    }
    Ok(Prepared {
        request,
        binding,
        store: Some(store),
        recovered: None,
    })
}

fn preparation_current(state: &State, request: &Preparation) -> bool {
    state.feature_context.as_ref() == Some(&request.context)
        && request.context.account_id == state.public_key
        && request.context.generation == state.feature_generation
        && super::request_snapshot_current(state)
        && state.tab == Tab::Apps
        && state.modal.is_none()
        && !state.navigation_open
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
        && state.selected_app.as_deref() == Some(request.app.id.as_str())
        && state
            .snapshot
            .apps
            .iter()
            .filter(|app| app.id == request.app.id)
            .count()
            == 1
        && state.snapshot.apps.iter().any(|app| app == &request.app)
        && managed::state(&state.managed_folders.runtime).context() == Some(&request.context)
        && presentation::is_quiescent(&state.managed_folders.ui)
}

pub(super) fn prepared(
    state: &mut State,
    request: Preparation,
    result: Result<Prepared, String>,
) -> Task<Message> {
    if state.managed_folders.preparation.as_ref() != Some(&request) {
        return Task::none();
    }
    state.managed_folders.preparation = None;
    let cancelled = state.managed_folders.preparation_cancelled;
    state.managed_folders.preparation_cancelled = false;
    if state.pending_operation == Some("Reviewing integration") {
        state.pending_operation = None;
    }
    match result {
        Ok(prepared) if prepared.request == request && prepared.recovered.is_some() => {
            let intent = prepared
                .recovered
                .as_ref()
                .expect("matched recovered intent")
                .clone();
            let Some(store) = prepared.store else {
                return removed_failure(state, "The previous removal store is unavailable.".into());
            };
            state.managed_folders.removal_store = Some(store);
            state.managed_folders.removal = Some(Removal {
                context: request.context,
                app_id: request.app.id,
                started: false,
                unregistering: false,
                expected: intent.binding.clone(),
                intent: Some(intent),
                recover_only: true,
                job_sequence: 0,
            });
            state.status = Some((
                "Checking the previous removal before any new request.".into(),
                false,
            ));
            let task = advance_removal(state);
            Task::batch([task, super::continue_feature_retirement(state)])
        }
        Ok(prepared)
            if prepared.request == request
                && !cancelled
                && preparation_current(state, &request) =>
        {
            state.managed_folders.prepared = Some(prepared);
            state.pending_destructive = Some(super::DestructiveAction::DeleteApp(request.app.id));
            state.modal_error = None;
            state.modal = Some(super::Modal::ConfirmDestructive);
            super::keyboard::focus_if_present(format!(
                "centeral-control-36:{}",
                super::keyboard_target(Some(&Message::CloseModal))
            ))
        }
        Ok(_) => {
            let focus = if cancelled && preparation_current(state, &request) {
                state.status = Some(("Integration review cancelled.".into(), false));
                super::keyboard::focus_if_present(remove_focus_id(&request.app.id))
            } else {
                Task::none()
            };
            Task::batch([focus, super::continue_feature_retirement(state)])
        }
        Err(error) => {
            let focus = if preparation_current(state, &request) {
                state.status = Some((
                    if cancelled {
                        "Integration review cancelled.".into()
                    } else {
                        error
                    },
                    false,
                ));
                super::keyboard::focus_if_present(remove_focus_id(&request.app.id))
            } else {
                Task::none()
            };
            Task::batch([focus, super::continue_feature_retirement(state)])
        }
    }
}

pub(super) fn cancel_prepared(state: &mut State) {
    state.managed_folders.prepared = None;
}

pub(super) fn retry_removal(state: &mut State) -> Task<Message> {
    if let Some(removal) = &mut state.managed_folders.removal {
        removal.recover_only = true;
        if !removal.unregistering {
            state.managed_folders.removal_error = None;
        }
    }
    if state.managed_folders.removal.is_some() {
        advance_removal(state)
    } else {
        state.managed_folders.removal_error = None;
        advance_recovery(state)
    }
}

pub(super) fn begin_removal(state: &mut State, app_id: String) -> Task<Message> {
    if built_in_destination(&app_id).is_some() {
        return super::validation_error(
            state,
            "Use this built-in feature's controls to manage its work. Its integration cannot be removed here.",
        );
    }
    let Some(prepared) = state.managed_folders.prepared.as_ref() else {
        return super::validation_error(
            state,
            "Review the current registration before removing this integration.",
        );
    };
    if prepared.request.app.id != app_id
        || !preparation_current(state, &prepared.request)
        || prepared.binding.app != prepared.request.app
        || prepared.recovered.is_some()
        || state.managed_folders.removal.is_some()
    {
        return super::validation_error(
            state,
            "This integration changed. Refresh Apps and review it again.",
        );
    }
    let prepared = state
        .managed_folders
        .prepared
        .take()
        .expect("validated prepared removal");
    let Some(store) = prepared.store else {
        return super::validation_error(
            state,
            "This presentation fixture has no removal journal owner.",
        );
    };
    state.managed_folders.removal_store = Some(store);
    state.managed_folders.removal = Some(Removal {
        context: prepared.request.context,
        app_id,
        started: false,
        unregistering: false,
        expected: prepared.binding,
        intent: None,
        recover_only: false,
        job_sequence: 0,
    });
    state.managed_folders.removal_error = None;
    state.pending_operation = Some("Removing app");
    state.status = Some((
        "Saving this removal request before finishing the application's folder work.".into(),
        true,
    ));
    advance_removal(state)
}

fn removal_current(state: &State, removal: &Removal) -> bool {
    state.feature_context.as_ref() == Some(&removal.context)
        && state.public_key == removal.context.account_id
        && state.feature_generation == removal.context.generation
        && managed::state(&state.managed_folders.runtime).context() == Some(&removal.context)
        && state.feature_retirement.is_none()
        && !state.logging_out
        && state.closing_window.is_none()
}

fn start_removal_job(
    state: &mut State,
    mut removal: Removal,
    store: Store,
    persist_only: bool,
    fresh: bool,
) -> Task<Message> {
    let Some(sequence) = state.managed_folders.removal_job_sequence.checked_add(1) else {
        state.managed_folders.removal_error =
            Some("The original removal job sequence is exhausted.".into());
        return Task::none();
    };
    state.managed_folders.removal_job_sequence = sequence;
    removal.job_sequence = sequence;
    removal.unregistering = true;
    state.managed_folders.removal = Some(removal.clone());
    #[cfg(unix)]
    let joined = joined_recovery(state, &removal);
    Task::perform(
        async move {
            if persist_only {
                save_removal_intent(&removal, store).await
            } else {
                #[cfg(unix)]
                if let Some(joined) = joined {
                    return run_joined_removal(&removal, store, joined).await;
                }
                run_removal(&removal, store, fresh).await
            }
        },
        {
            let owner = state
                .managed_folders
                .removal
                .as_ref()
                .expect("retained job owner")
                .clone();
            move |result| Message::ManagedAppRemoved(Box::new((owner.clone(), result)))
        },
    )
}

pub(super) fn advance_removal(state: &mut State) -> Task<Message> {
    let Some(mut removal) = state.managed_folders.removal.clone() else {
        return Task::none();
    };
    if removal.unregistering || state.managed_folders.parked_for_provider_stop {
        return Task::none();
    }
    if parent_retiring(state) && removal.intent.is_some() {
        return Task::none();
    }
    if state.managed_folders.removal_error.is_some() {
        return Task::none();
    }
    if built_in_destination(&removal.app_id).is_some() {
        if removal.intent.is_none() {
            state.managed_folders.removal = None;
            state.managed_folders.removal_store = None;
            if state.pending_operation == Some("Removing app") {
                state.pending_operation = None;
            }
            state.status = Some((
                "Manage this built-in integration from its Files or Network controls.".into(),
                false,
            ));
            return Task::none();
        }
        // Historical accepted intent may only be queried/cancelled, never sent
        // as another unregister. Its actual completion owner stays retained.
        removal.recover_only = true;
        if let Some(owner) = &mut state.managed_folders.removal {
            owner.recover_only = true;
        }
    }
    let Some(store) = state.managed_folders.removal_store.clone() else {
        state.managed_folders.removal_error = Some("The original removal journal owner is unavailable. No replacement request was created.".into());
        return Task::none();
    };
    if removal.intent.is_none() {
        return start_removal_job(state, removal, store, true, false);
    }
    if removal.recover_only || !removal_current(state, &removal) {
        return start_removal_job(state, removal, store, false, false);
    }
    if !managed::data_is_quiescent(&state.managed_folders.runtime)
        || !features::files::is_quiescent(&state.files)
        || !presentation::is_quiescent(&state.managed_folders.ui)
    {
        return Task::none();
    }
    if managed::can_remove_application(&state.managed_folders.runtime, &removal.app_id) {
        return start_removal_job(state, removal, store, false, true);
    }
    if !removal.started {
        if !managed::hold_application(&mut state.managed_folders.runtime, &removal.app_id) {
            state.managed_folders.removal_error = Some("The original application folder owner changed. Retry to cancel or reconcile this removal.".into());
            return Task::none();
        }
        if let Some(target) = &mut state.managed_folders.removal {
            target.started = true;
        }
        let task = dispatch(
            state,
            managed::Message::Run(Box::new(managed::Action::StopApplication(removal.app_id))),
        );
        if !managed::data_is_quiescent(&state.managed_folders.runtime) {
            return task;
        }
    }
    state.managed_folders.removal_error = Some(managed::state(&state.managed_folders.runtime).error()
        .unwrap_or("The application's folder work is not fully stopped. Retry to reconcile or cancel this removal.").to_owned());
    state.pending_operation = None;
    Task::none()
}

async fn disk<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "Integration removal storage worker stopped".to_owned())?
}

async fn save_removal_intent(removal: &Removal, store: Store) -> Result<RemovalResult, String> {
    let expected = removal.expected.clone();
    disk(move || {
        store.reconcile()?;
        let intent = match store.pending()? {
            Some(intent) if intent.binding == expected => intent,
            Some(_) => {
                return Err(
                    "A different removal intent is already retained for this application.".into(),
                );
            }
            None => store.allocate(expected)?,
        };
        Ok(RemovalResult::IntentSaved(intent))
    })
    .await
}

fn receipt_closes_original(intent: &Intent, receipt: &AppUnregisterOperationRecord) -> bool {
    if receipt.operation_id != intent.operation_id || receipt.expected != intent.binding {
        return false;
    }
    if receipt.decision_provider_instance == intent.binding.provider_instance {
        return true;
    }
    if !intent.dispatch_requested && matches!(receipt.outcome, AppUnregisterOutcome::Cancelled) {
        return true;
    }
    matches!(&receipt.closure_basis, Some(AppUnregisterClosureBasis::JoinedOriginalProvider { provider_instance, retirement_id })
        if provider_instance == &intent.binding.provider_instance && *retirement_id != 0
            && matches!(receipt.outcome, AppUnregisterOutcome::Cancelled | AppUnregisterOutcome::Rejected { .. }))
}

trait RemovalTransport: Sync {
    fn account(&self) -> impl std::future::Future<Output = Result<String, String>> + Send;
    fn unregister(
        &self,
        intent: Intent,
    ) -> impl std::future::Future<Output = Result<AppUnregisterOperationRecord, String>> + Send;
    fn query(
        &self,
        intent: Intent,
    ) -> impl std::future::Future<Output = Result<Option<AppUnregisterOperationRecord>, String>> + Send;
    fn cancel(
        &self,
        intent: Intent,
    ) -> impl std::future::Future<Output = Result<AppUnregisterOperationRecord, String>> + Send;
    fn retire(
        &self,
        intent: Intent,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}
impl RemovalTransport for centeral_sdk::Client {
    async fn account(&self) -> Result<String, String> {
        self.identity()
            .await
            .map(|(account, _)| account)
            .map_err(|e| e.to_string())
    }
    async fn unregister(&self, intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        self.unregister_app_idempotent(intent.operation_id, intent.binding)
            .await
            .map_err(|e| e.to_string())
    }
    async fn query(&self, intent: Intent) -> Result<Option<AppUnregisterOperationRecord>, String> {
        self.app_unregister_operation(intent.operation_id, &intent.binding.account_public_key)
            .await
            .map_err(|e| e.to_string())
    }
    async fn cancel(&self, intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        self.cancel_app_unregister_operation(intent.operation_id, intent.binding)
            .await
            .map_err(|e| e.to_string())
    }
    async fn retire(&self, intent: Intent) -> Result<(), String> {
        self.retire_app_unregister_through(
            &intent.operation_id.namespace,
            intent.operation_id.sequence,
            &intent.binding.account_public_key,
        )
        .await
        .map_err(|e| e.to_string())
    }
}

#[cfg(unix)]
struct JoinedRecovery {
    runtime: centeral::service::ServiceRuntime,
    context: features::Context,
    joined: std::sync::Arc<centeral::service::JoinedAppUnregisterProvider>,
}

#[cfg(unix)]
fn joined_recovery(state: &State, removal: &Removal) -> Option<JoinedRecovery> {
    let context = state.feature_context.as_ref()?;
    if !resume_context_current(state, context)
        || context.account_id != removal.expected.account_public_key
        || removal.intent.is_none()
    {
        return None;
    }
    let joined = state
        .managed_folders
        .joined_providers
        .iter()
        .find(|joined| {
            joined.identity().account_public_key() == removal.expected.account_public_key
                && joined.identity().provider_instance() == removal.expected.provider_instance
        })?
        .clone();
    Some(JoinedRecovery {
        runtime: state.service_runtime.as_ref()?.clone(),
        context: context.clone(),
        joined,
    })
}

#[cfg(unix)]
struct JoinedRemovalTransport {
    client: centeral_sdk::Client,
    recovery: JoinedRecovery,
}

#[cfg(unix)]
impl JoinedRemovalTransport {
    async fn cancel_after_join(
        &self,
        intent: Intent,
    ) -> Result<AppUnregisterOperationRecord, String> {
        use centeral_sdk::protocol::Response;
        let app_id = intent.binding.app.id.clone();
        match self
            .recovery
            .runtime
            .cancel_app_unregister_after_join(
                &self.recovery.joined,
                &app_id,
                intent.operation_id,
                intent.binding,
            )
            .await
        {
            Response::AppUnregisterOperation(Some(record)) => Ok(record),
            Response::Error { code, message } => Err(format!("{code}: {message}")),
            _ => Err("The joined Provider returned an unexpected removal response.".into()),
        }
    }
}

#[cfg(unix)]
impl RemovalTransport for JoinedRemovalTransport {
    async fn account(&self) -> Result<String, String> {
        RemovalTransport::account(&self.client).await
    }
    async fn unregister(&self, _intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        Err("Joined Provider recovery cannot dispatch a new removal.".into())
    }
    async fn query(&self, intent: Intent) -> Result<Option<AppUnregisterOperationRecord>, String> {
        // The trusted core method returns an existing exact decision or fences
        // absent original work; only the real joined owner supplies its basis.
        self.cancel_after_join(intent).await.map(Some)
    }
    async fn cancel(&self, intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        self.cancel_after_join(intent).await
    }
    async fn retire(&self, intent: Intent) -> Result<(), String> {
        RemovalTransport::retire(&self.client, intent).await
    }
}

#[cfg(unix)]
async fn run_joined_removal(
    removal: &Removal,
    store: Store,
    recovery: JoinedRecovery,
) -> Result<RemovalResult, String> {
    let client = centeral_sdk::Client::connect_to_endpoint(
        removal.app_id.clone(),
        recovery.context.endpoint.clone(),
    )
    .await
    .map_err(|error| error.to_string())?;
    let transport = JoinedRemovalTransport { client, recovery };
    drive_removal(removal, store, false, &transport).await
}

async fn run_removal(
    removal: &Removal,
    store: Store,
    fresh: bool,
) -> Result<RemovalResult, String> {
    let client = centeral_sdk::Client::connect_to_endpoint(
        removal.app_id.clone(),
        removal.context.endpoint.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;
    drive_removal(removal, store, fresh, &client).await
}

async fn drive_removal(
    removal: &Removal,
    store: Store,
    fresh: bool,
    client: &impl RemovalTransport,
) -> Result<RemovalResult, String> {
    let expected = removal.expected.clone();
    let operation = removal
        .intent
        .as_ref()
        .ok_or("The original removal operation is missing")?
        .operation_id
        .clone();
    let read = store.clone();
    let (pending, terminal) = disk(move || {
        read.reconcile()?;
        Ok((read.pending()?, read.last_terminal()?))
    })
    .await?;
    let intent = match pending {
        Some(intent) if intent.binding == expected && intent.operation_id == operation => intent,
        Some(_) => {
            return Err(
                "The retained removal operation changed. No new unregister was sent.".into(),
            );
        }
        None => {
            let terminal = terminal.ok_or("The original removal history disappeared")?;
            if terminal.intent.binding != expected || terminal.intent.operation_id != operation {
                return Err("The retained removal receipt belongs to another request.".into());
            }
            let receipt = terminal
                .intent
                .terminal
                .as_ref()
                .ok_or("The retired removal has no terminal receipt")?;
            if !receipt_closes_original(&terminal.intent, receipt) {
                return Err("The original removal remains unconfirmed.".into());
            }
            return Ok(RemovalResult::Terminal(terminal));
        }
    };
    let account = client.account().await?;
    if account != expected.account_public_key {
        return Err(
            "The original Provider account is unavailable. Removal was not rebound.".into(),
        );
    }
    let receipt = if let Some(receipt) = intent
        .terminal
        .as_ref()
        .filter(|receipt| receipt_closes_original(&intent, receipt))
    {
        receipt.clone()
    } else if fresh && !intent.dispatch_requested && intent.terminal.is_none() {
        let writing = store.clone();
        let id = operation.clone();
        disk(move || writing.mark_dispatch_requested(&id)).await?;
        client.unregister(intent.clone()).await?
    } else {
        match client.query(intent.clone()).await? {
            Some(receipt) => receipt,
            None => client.cancel(intent.clone()).await?,
        }
    };
    if receipt.operation_id != operation || receipt.expected != expected {
        return Err("The Provider returned a different removal receipt.".into());
    }
    let writing = store.clone();
    let saved = receipt.clone();
    let intent = disk(move || writing.record_terminal(saved)).await?;
    if !receipt_closes_original(&intent, &receipt) {
        return Err("The replacement Provider receipt does not establish completion of the original removal. Its original operation is retained.".into());
    }
    let writing = store.clone();
    let id = operation.clone();
    disk(move || writing.mark_retirement_requested(&id)).await?;
    client.retire(intent).await?;
    let terminal =
        disk(move || store.finish_retired(&operation, RetirementEvidence::Acknowledged)).await?;
    Ok(RemovalResult::Terminal(terminal))
}

fn removal_result_text(record: &AppUnregisterOperationRecord) -> String {
    match &record.outcome {
        AppUnregisterOutcome::Applied => "The original registration and its current saved resources were removed. Provider cleanup was queued; local folders and files were kept.".into(),
        AppUnregisterOutcome::Cancelled => "The previous removal was cancelled. Refresh Apps and review the current registration before another removal.".into(),
        AppUnregisterOutcome::Rejected { .. } => "The original registration was not removed. Refresh Apps and review its current state before another removal.".into(),
    }
}

pub(super) fn removed(
    state: &mut State,
    removal: Removal,
    result: Result<RemovalResult, String>,
) -> Task<Message> {
    let Some(owner) = state.managed_folders.removal.as_ref() else {
        return Task::none();
    };
    let mut callback_owner = removal.clone();
    callback_owner.recover_only = owner.recover_only;
    if owner != &callback_owner || !owner.unregistering {
        return Task::none();
    }
    let current = removal_current(state, &removal);
    if let Some(owner) = &mut state.managed_folders.removal {
        owner.unregistering = false;
    }
    match result {
        Ok(RemovalResult::IntentSaved(intent)) if intent.binding == removal.expected => {
            if let Some(owner) = &mut state.managed_folders.removal {
                owner.intent = Some(intent);
                owner.recover_only |= !current;
            }
            let continuation = advance_removal(state);
            Task::batch([continuation, super::continue_feature_retirement(state)])
        }
        Ok(RemovalResult::Terminal(terminal)) => {
            let Some(record) = terminal.intent.terminal.as_ref() else {
                return removed_failure(
                    state,
                    "The removal completion has no durable receipt.".into(),
                );
            };
            let valid = removal.intent.as_ref().is_some_and(|intent| {
                intent.binding == terminal.intent.binding
                    && intent.operation_id == terminal.intent.operation_id
                    && (!intent.dispatch_requested || terminal.intent.dispatch_requested)
                    && terminal.intent.retirement_requested
                    && receipt_closes_original(&terminal.intent, record)
            });
            if !valid {
                return removed_failure(
                    state,
                    "The original removal completion did not match its retained operation.".into(),
                );
            }
            state.managed_folders.removal = None;
            state.managed_folders.removal_store = None;
            state.managed_folders.removal_error = None;
            if state.pending_operation == Some("Removing app") {
                state.pending_operation = None;
            }
            let task = if current {
                super::update_inner(
                    state,
                    Message::AsyncFinished(Ok(removal_result_text(record))),
                )
            } else {
                Task::none()
            };
            if state.managed_folders.recovery_remaining.is_empty() {
                // Recheck the account journal set before releasing retained
                // Provider proofs or admitting managed work on the successor.
                state.managed_folders.scanned_context = None;
                state
                    .managed_folders
                    .recovery_context
                    .get_or_insert(removal.context.clone());
            }
            let recovery = advance_recovery(state);
            Task::batch([task, recovery, super::continue_feature_retirement(state)])
        }
        Ok(_) => removed_failure(
            state,
            "The saved removal intent changed before completion.".into(),
        ),
        Err(error) => removed_failure(state, error),
    }
}

fn removed_failure(state: &mut State, error: String) -> Task<Message> {
    if let Some(owner) = &mut state.managed_folders.removal {
        owner.recover_only = true;
        owner.unregistering = false;
    }
    let message = format!("The original removal is not yet confirmed: {error}");
    state.managed_folders.removal_error = Some(message.clone());
    if state
        .managed_folders
        .removal
        .as_ref()
        .is_some_and(|owner| state.feature_context.as_ref() != Some(&owner.context))
    {
        state.feature_shutdown_report = Some(message);
    }
    if state.pending_operation == Some("Removing app") {
        state.pending_operation = None;
    }
    state.status = Some(("Removal needs attention. Retry checks or cancels the original operation; it will not remove a replacement registration.".into(), false));
    super::continue_feature_retirement(state)
}

pub(super) fn preparation_view(state: &State, app_id: &str) -> Option<(u64, bool)> {
    let request = state.managed_folders.preparation.as_ref()?;
    (request.app.id == app_id && preparation_current(state, request)).then_some((
        request.sequence,
        state.managed_folders.preparation_cancelled,
    ))
}

fn remove_focus_id(app_id: &str) -> String {
    format!(
        "centeral-control-8:{}",
        super::keyboard_target(Some(&Message::RequestDestructive(
            super::DestructiveAction::DeleteApp(app_id.to_owned())
        )))
    )
}

pub(super) fn cancel_preparation(state: &mut State, sequence: u64) -> Task<Message> {
    let Some(request) = state.managed_folders.preparation.as_ref() else {
        return Task::none();
    };
    if request.sequence != sequence || state.managed_folders.preparation_cancelled {
        return Task::none();
    }
    let focus = preparation_current(state, request)
        .then(|| super::app_navigation_id(state, &request.app.id, "back"));
    state.managed_folders.preparation_cancelled = true;
    state.status = Some((
        "Cancelling the integration review; waiting for its read to finish.".into(),
        false,
    ));
    focus.map_or_else(Task::none, super::keyboard::focus_if_present)
}

pub(super) fn removal_needs_retry(state: &State) -> bool {
    state.managed_folders.removal_error.is_some()
        && state.managed_folders.recovery_request.is_none()
        && state.managed_folders.preparation.is_none()
        && state
            .managed_folders
            .removal
            .as_ref()
            .is_none_or(|owner| !owner.unregistering)
}

#[cfg(test)]
pub(super) fn prepared_presentation_fixture(state: &State) -> (Preparation, Prepared) {
    let request = state
        .managed_folders
        .preparation
        .as_ref()
        .expect("actual pending preparation")
        .clone();
    let binding = AppRegistrationBinding {
        account_public_key: request.context.account_id.clone(),
        provider_instance: "c".repeat(32),
        app: request.app.clone(),
        registration_revision: "fixture-registration-1".into(),
    };
    // No journal/backend authority: this fixture exercises review, Cancel and
    // focus only. It cannot pass begin_removal's real store-owner check.
    let prepared = Prepared {
        request: request.clone(),
        binding,
        store: None,
        recovered: None,
    };
    (request, prepared)
}

pub(super) fn reviewed_registration(state: &State) -> Option<&AppRegistrationBinding> {
    let prepared = state.managed_folders.prepared.as_ref()?;
    let request = &prepared.request;
    (state.feature_context.as_ref() == Some(&request.context)
        && request.context.account_id == state.public_key
        && request.context.generation == state.feature_generation
        && super::request_snapshot_current(state)
        && state.snapshot.apps.iter().filter(|app| app.id == request.app.id).count() == 1
        && state.snapshot.apps.iter().any(|app| app == &request.app)
        && matches!(state.pending_destructive.as_ref(), Some(super::DestructiveAction::DeleteApp(app)) if app == &request.app.id))
        .then_some(&prepared.binding)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryRequest {
    context: features::Context,
    sequence: u64,
    remaining: Option<Vec<String>>,
}
#[derive(Clone, Debug)]
pub struct RecoveryBatch {
    pending: Option<(Store, Intent)>,
    remaining: Vec<String>,
}

fn advance_recovery(state: &mut State) -> Task<Message> {
    if state.managed_folders.parked_for_provider_stop
        || parent_retiring(state)
        || state.managed_folders.recovery_request.is_some()
        || state.managed_folders.removal.is_some()
        || state.managed_folders.preparation.is_some()
        || state.managed_folders.removal_error.is_some()
    {
        return Task::none();
    }
    let context = match state
        .managed_folders
        .recovery_context
        .clone()
        .or_else(|| state.feature_context.clone())
    {
        Some(context) => context,
        None => return Task::none(),
    };
    let fresh_scan = state.managed_folders.scanned_context.as_ref() != Some(&context);
    if !fresh_scan && state.managed_folders.recovery_remaining.is_empty() {
        return Task::none();
    }
    let Some(sequence) = state.managed_folders.preparation_sequence.checked_add(1) else {
        state.managed_folders.removal_error =
            Some("The removal recovery sequence is exhausted.".into());
        return Task::none();
    };
    state.managed_folders.preparation_sequence = sequence;
    let request = RecoveryRequest {
        context: context.clone(),
        sequence,
        remaining: if fresh_scan {
            None
        } else {
            Some(std::mem::take(
                &mut state.managed_folders.recovery_remaining,
            ))
        },
    };
    state.managed_folders.recovery_context = Some(context);
    state.managed_folders.recovery_request = Some(request.clone());
    Task::perform(read_recovery(request.clone()), move |result| {
        Message::ManagedAppRemovalRecovered(Box::new((request.clone(), result)))
    })
}

async fn read_recovery(request: RecoveryRequest) -> Result<RecoveryBatch, String> {
    disk(move || {
        let mut apps = match request.remaining {
            Some(apps) => apps,
            None => {
                Store::pending_app_ids(&request.context.config_dir, &request.context.account_id)?
            }
        };
        while !apps.is_empty() {
            let app = apps.remove(0);
            let store = Store::open(
                request.context.config_dir.clone(),
                request.context.account_id.clone(),
                app,
            )?;
            store.reconcile()?;
            if let Some(intent) = store.pending()? {
                return Ok(RecoveryBatch {
                    pending: Some((store, intent)),
                    remaining: apps,
                });
            }
        }
        Ok(RecoveryBatch {
            pending: None,
            remaining: vec![],
        })
    })
    .await
}

pub(super) fn recovered(
    state: &mut State,
    request: RecoveryRequest,
    result: Result<RecoveryBatch, String>,
) -> Task<Message> {
    if state.managed_folders.recovery_request.as_ref() != Some(&request) {
        return Task::none();
    }
    state.managed_folders.recovery_request = None;
    match result {
        Ok(batch) => {
            state.managed_folders.scanned_context = Some(request.context.clone());
            state.managed_folders.recovery_remaining = batch.remaining;
            if let Some((store, intent)) = batch.pending {
                state.managed_folders.removal_store = Some(store);
                state.managed_folders.removal = Some(Removal {
                    context: request.context,
                    app_id: intent.binding.app.id.clone(),
                    started: false,
                    unregistering: false,
                    expected: intent.binding.clone(),
                    intent: Some(intent),
                    recover_only: true,
                    job_sequence: 0,
                });
                let recovery = advance_removal(state);
                return Task::batch([recovery, super::continue_feature_retirement(state)]);
            }
            state.managed_folders.recovery_context = None;
            #[cfg(unix)]
            state.managed_folders.joined_providers.retain(|joined| {
                joined.identity().account_public_key() != request.context.account_id
            });
            let activation = if resume_context_current(state, &request.context) {
                bind(state, request.context)
            } else {
                Task::none()
            };
            Task::batch([activation, super::continue_feature_retirement(state)])
        }
        Err(error) => {
            // Keep the exact account scope for explicit retry; no fresh removal
            // is admitted on an unreadable or ambiguous history.
            state.managed_folders.scanned_context = None;
            state.managed_folders.recovery_remaining.clear();
            state.managed_folders.removal_error = Some(format!(
                "Previous integration removal history needs attention: {error}"
            ));
            super::continue_feature_retirement(state)
        }
    }
}

fn removal_history_ready(state: &State) -> bool {
    state
        .feature_context
        .as_ref()
        .is_some_and(|context| state.managed_folders.scanned_context.as_ref() == Some(context))
        && state.managed_folders.recovery_request.is_none()
        && state.managed_folders.recovery_remaining.is_empty()
        && state.managed_folders.removal.is_none()
        && state.managed_folders.removal_error.is_none()
}

#[cfg(test)]
pub(super) fn empty_removal_history_fixture(state: &mut State) {
    // Presentation-only fixture: no pending history or runtime is manufactured.
    state.managed_folders.scanned_context = state.feature_context.clone();
}

#[cfg(all(test, unix))]
pub(super) fn retained_joined_provider_ids(state: &State) -> Vec<(String, String, u64)> {
    state
        .managed_folders
        .joined_providers
        .iter()
        .map(|joined| {
            let identity = joined.identity();
            (
                identity.account_public_key().to_owned(),
                identity.provider_instance().to_owned(),
                identity.retirement_id(),
            )
        })
        .collect()
}

#[cfg(all(test, unix))]
pub(super) fn expect_joined_provider_fixture(state: &mut State) {
    // Represents pending history scope only; no runtime proof is fabricated.
    state.managed_folders.recovery_context = state.feature_context.clone();
}

#[cfg(test)]
pub(super) fn removal_close_error_fixture(state: &mut State, message: &str) {
    // Error-only presentation fixture: no journal, Provider, or proof is created.
    state.managed_folders.removal_error = Some(message.to_owned());
}
