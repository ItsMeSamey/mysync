use super::*;
include!("managed_app_semantic_tests.rs");
include!("removal_driver_tests.rs");
use centeral_sdk::managed_sync::{
    ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncRequestRecord,
    ManagedSyncStatus,
};

fn context() -> features::Context {
    features::Context {
        account_id: "a".repeat(64),
        generation: 17,
        endpoint: centeral_sdk::Endpoint {
            port: 32123,
            token: "b".repeat(64),
        },
        config_dir: "/owned/nonexistent-provider".into(),
    }
}
fn pending() -> (State, managed::Completion) {
    let mut state = super::super::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.public_key = context().account_id;
    state.feature_context = Some(context());
    let mut managed = managed::State::default();
    managed.set_context(Some(context()));
    let ticket = managed.admit(managed::Action::Refresh).unwrap();
    let completion = managed::Completion {
        peer: None,
        ticket,
        operation: Ok("Owned fixture refresh".into()),
        snapshot: Ok(managed::Snapshot {
            local_reports: Vec::new(),
            account_id: context().account_id,
            attachments: vec![],
            requests: vec![],
            pending_approvals: vec![],
        }),
    };
    state.managed_folders.runtime = managed::Runtime::fixture_state(managed);
    (state, completion)
}

#[test]
fn closing_routes_only_exact_managed_completion_and_keeps_pending_barrier() {
    let (mut state, completion) = pending();
    state.closing_window = Some(iced::window::Id::unique());
    assert!(!is_quiescent(&state));
    assert_eq!(
        super::super::update(
            &mut state,
            Message::Managed(managed::Message::Run(Box::new(managed::Action::Refresh)))
        )
        .units(),
        0
    );
    let mut stale = completion.clone();
    stale.ticket.serial += 1;
    drop(super::super::update(
        &mut state,
        Message::Managed(managed::Message::Finished(Box::new(stale))),
    ));
    assert!(
        !is_quiescent(&state),
        "a different receipt cannot release the owned operation"
    );
    drop(super::super::update(
        &mut state,
        Message::Managed(managed::Message::Finished(Box::new(completion))),
    ));
    assert!(
        is_quiescent(&state),
        "normal close must consume the actual completion"
    );
    assert!(state.service_runtime.is_none() && state.swarm.is_none());

    // A peer observation leaves native data admission open, while normal close
    // must still wait for its exact retained result. This is admission evidence,
    // not a physical folder execution or network-query fixture.
    let mut state = super::super::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    let mut model = features::managed_files_view::local_report_render_fixture("completed");
    let row = model.attachments()[0].clone();
    let peer_context = model.context().unwrap().clone();
    assert!(model.peer_control(&managed::PeerAction::Toggle(Box::new(row.clone()))));
    let ticket = model
        .admit(managed::Action::Peer(model.peer_inventory(&row).unwrap()))
        .unwrap();
    state.public_key = peer_context.account_id.clone();
    state.feature_generation = peer_context.generation;
    state.feature_context = Some(peer_context);
    state.managed_folders.runtime = managed::Runtime::fixture_state(model);
    assert!(managed::data_is_quiescent(&state.managed_folders.runtime));
    assert!(
        !blocks_native(&state),
        "peer observation must not gate native data admission"
    );
    assert!(!is_quiescent(&state));
    managed::hide_peer(&mut state.managed_folders.runtime);
    assert!(
        !is_quiescent(&state),
        "hiding does not join the original observation"
    );
    state.closing_window = Some(iced::window::Id::unique());
    let completion = managed::Completion {
        peer: Some(managed::PeerResult::Cancelled),
        ticket,
        operation: Ok("Observation canceled".into()),
        snapshot: Err("No data snapshot for observation".into()),
    };
    let mut stale = completion.clone();
    stale.ticket.serial += 1;
    drop(super::super::update(
        &mut state,
        Message::Managed(managed::Message::Finished(Box::new(stale))),
    ));
    assert!(!is_quiescent(&state));
    drop(super::super::update(
        &mut state,
        Message::Managed(managed::Message::Finished(Box::new(completion))),
    ));
    assert!(is_quiescent(&state));
    assert!(shutdown_error(&state).is_none());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

#[test]
fn retired_unregister_failure_retains_original_operation_after_completion() {
    let mut state = super::super::empty_fixture_state::empty_state();
    state.closing_window = Some(iced::window::Id::unique());
    state.pending_operation = Some("Removing app");
    let removal = Removal {
        context: context(),
        app_id: "org.example.browser".into(),
        expected: removal_binding("org.example.browser"),
        intent: None,
        recover_only: false,
        job_sequence: 0,
        started: true,
        unregistering: true,
    };
    state.managed_folders.removal = Some(removal.clone());
    assert!(!is_quiescent(&state));
    drop(super::super::update(
        &mut state,
        Message::ManagedAppRemoved(Box::new((
            removal,
            Err("Original reply was unavailable".into()),
        ))),
    ));
    assert!(!is_quiescent(&state));
    assert!(state.managed_folders.removal.as_ref().unwrap().recover_only);
    assert!(
        !state
            .managed_folders
            .removal
            .as_ref()
            .unwrap()
            .unregistering
    );
    assert!(state.pending_operation.is_none());
    assert!(
        shutdown_error(&state)
            .unwrap()
            .contains("not yet confirmed")
    );
    assert!(
        state
            .feature_shutdown_report
            .as_deref()
            .unwrap()
            .contains("Original reply was unavailable")
    );
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

#[test]
fn removal_waits_for_admitted_folder_work_before_any_unregister_task() {
    let (mut state, _) = pending();
    let (_directory, store, removal) = removal_owner_fixture("org.example.browser");
    state.managed_folders.removal_store = Some(store);
    state.managed_folders.removal = Some(removal);
    state.feature_generation = context().generation;
    state.pending_operation = Some("Removing app");
    assert_eq!(advance_removal(&mut state).units(), 0);
    let removal = state.managed_folders.removal.as_ref().unwrap();
    assert!(!removal.started && !removal.unregistering);
    assert!(!managed::is_quiescent(&state.managed_folders.runtime));
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

fn request() -> ManagedSyncRequestRecord {
    use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};
    let app = "org.example.browser";
    let set_id = "c".repeat(32);
    ManagedSyncRequestRecord {
        app_id: app.into(),
        operation_id: ManagedSyncOperationId {
            namespace: "d".repeat(32),
            sequence: 1,
        },
        intent: ManagedSyncIntent {
            expected_account: context().account_id,
            descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                set_id: set_id.clone(),
                name: "Browser files".into(),
            },
            expected_bundle: [
                ("files", ResourceKind::Hyperdrive),
                ("manifest", ResourceKind::KeyValue),
                ("entries", ResourceKind::AppendOnlyLog),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (suffix, kind))| ResourceRecord {
                key: ResourceKey {
                    app_id: app.into(),
                    resource_id: format!("sync/{set_id}/{suffix}"),
                },
                display_name: suffix.into(),
                kind,
                public_key: format!("{:064x}", index + 1),
                metadata: std::collections::BTreeMap::from([
                    ("centeralsync.set_id".into(), set_id.clone()),
                    ("centeralsync.alpha".into(), "true".into()),
                ]),
            })
            .collect(),
            suggested_name: "Browser files".into(),
        },
        revision: 1,
        status: ManagedSyncStatus::Pending,
        attachment_id: None,
        selected_mode: None,
    }
}

#[test]
fn picker_completion_drains_during_close_without_restoring_retired_review() {
    let (mut state, mut completion) = pending();
    completion
        .snapshot
        .as_mut()
        .unwrap()
        .requests
        .push(request());
    let mut model = managed::State::default();
    model.set_context(Some(context()));
    let ticket = model.admit(managed::Action::Refresh).unwrap();
    completion.ticket = ticket;
    assert!(model.finish(completion).is_none());
    state.managed_folders.runtime = managed::Runtime::fixture_state(model);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    let (_, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        presentation::Message::Review(context(), request()),
    );
    assert!(effect.is_none());
    let (_, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        presentation::Message::ChooseFolder(1),
    );
    let Some(presentation::Effect::ChooseFolder(token)) = effect else {
        panic!("actual reviewed picker intent expected")
    };
    assert!(!presentation::is_quiescent(&state.managed_folders.ui));
    drop(retire(&mut state));
    state.feature_context = None;
    state.closing_window = Some(iced::window::Id::unique());
    assert!(!is_quiescent(&state));
    drop(super::super::update(
        &mut state,
        Message::ManagedUi(presentation::Message::FolderChosen(token, Ok(None))),
    ));
    assert!(is_quiescent(&state));
    assert!(!presentation::has_form(
        &state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime)
    ));
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

fn built_in_cases() -> [(&'static str, BuiltInDestination); 4] {
    #[cfg(not(feature = "qa-app-id"))]
    const NETWORK: &str = "com.smallthingz.centeral.network";
    #[cfg(feature = "qa-app-id")]
    const NETWORK: &str = "com.smallthingz.centeral.network.qa";
    [
        (centeralsync_core::APP_ID, BuiltInDestination::FolderSync),
        (features::TRANSFERS_APP_ID, BuiltInDestination::FileSend),
        (features::TUNNELS_APP_ID, BuiltInDestination::Tunnels),
        (NETWORK, BuiltInDestination::Internet),
    ]
}
fn built_in_parent(app_id: &str) -> State {
    let mut state = loaded_parent();
    state.managed_folders = Owner::default();
    state.tab = Tab::Apps;
    state.selected_app = Some(app_id.into());
    state.snapshot.apps = vec![centeral_sdk::protocol::AppRecord {
        id: app_id.into(),
        display_name: "Owned fixture integration".into(),
        protocols: vec![],
    }];
    state
}

#[test]
fn built_in_integrations_route_exactly_without_managed_folder_owner() {
    for (app, destination) in built_in_cases() {
        assert_eq!(built_in_destination(app), Some(destination));
        let mut state = built_in_parent(app);
        assert!(
            managed::state(&state.managed_folders.runtime)
                .context()
                .is_none()
        );
        assert!(can_open_application(&state, app));
        let task = open_application(&mut state, app.into());
        drop(task); // Only ordinary navigation/focus tasks; no runtime work is polled.
        match destination {
            BuiltInDestination::FolderSync => {
                assert_eq!(state.tab, Tab::Files);
                assert_eq!(state.files_pane, FilesPane::FolderSync);
            }
            BuiltInDestination::FileSend => {
                assert_eq!(state.tab, Tab::Files);
                assert_eq!(state.files_pane, FilesPane::Send);
            }
            BuiltInDestination::Tunnels => {
                assert_eq!(state.tab, Tab::Tunnels);
                assert_eq!(state.network_pane, NetworkPane::Tunnels);
            }
            BuiltInDestination::Internet => {
                assert_eq!(state.tab, Tab::Tunnels);
                assert_eq!(state.network_pane, NetworkPane::Internet);
            }
        }
        assert!(
            managed::state(&state.managed_folders.runtime)
                .context()
                .is_none()
        );
        assert!(state.service_runtime.is_none() && state.swarm.is_none());
        assert!(is_quiescent(&state));
    }
}

#[test]
fn builtin_identity_classifier_does_not_reserve_lookalikes_or_other_package_flavors() {
    for (app, _) in built_in_cases() {
        for other in [
            format!("{app}.external"),
            format!(" {app}"),
            app.to_uppercase(),
            app.strip_suffix(".qa")
                .map_or_else(|| format!("{app}.qa"), str::to_owned),
        ] {
            assert!(built_in_destination(&other).is_none(), "{other}");
        }
    }
    assert!(built_in_destination("org.example.browser").is_none());
    assert!(built_in_destination("").is_none());
    let state = built_in_parent("org.example.browser");
    assert!(
        !can_open_application(&state, "org.example.browser"),
        "external integrations still require the managed context"
    );
}

#[test]
fn builtin_navigation_rejects_replaced_account_generation_and_registration() {
    for (app, _) in built_in_cases() {
        for changed in 0..5 {
            let mut state = built_in_parent(app);
            match changed {
                0 => state.public_key = "f".repeat(64),
                1 => state.feature_generation += 1,
                2 => state.snapshot.apps.push(state.snapshot.apps[0].clone()),
                3 => state.closing_window = Some(iced::window::Id::unique()),
                _ => state.modal = Some(super::super::Modal::Connect),
            }
            assert!(!can_open_application(&state, app));
            assert_eq!(open_application(&mut state, app.into()).units(), 0);
            assert_eq!(state.tab, Tab::Apps);
            assert!(state.service_runtime.is_none() && state.swarm.is_none());
        }
    }
}

#[test]
fn builtin_removal_cannot_hold_stop_or_unregister_and_retains_dispatched_owner() {
    for (app, _) in built_in_cases() {
        let mut state = built_in_parent(app);
        state.managed_folders = loaded_parent().managed_folders;
        assert_eq!(
            managed::state(&state.managed_folders.runtime).context(),
            state.feature_context.as_ref()
        );
        assert_eq!(begin_removal(&mut state, app.into()).units(), 0);
        assert!(state.managed_folders.removal.is_none());
        assert!(state.pending_operation.is_none());
        assert!(!managed::state(&state.managed_folders.runtime).application_held(app));
        assert!(
            managed::state(&state.managed_folders.runtime)
                .pending()
                .is_none()
        );
        for unregistering in [false, true] {
            let removal = Removal {
                context: context(),
                app_id: app.into(),
                expected: removal_binding(app),
                intent: None,
                recover_only: false,
                job_sequence: 0,
                started: false,
                unregistering,
            };
            state.managed_folders.removal = Some(removal.clone());
            state.pending_operation = Some("Removing app");
            assert_eq!(advance_removal(&mut state).units(), 0);
            if unregistering {
                assert_eq!(state.managed_folders.removal.as_ref(), Some(&removal));
                assert_eq!(state.pending_operation, Some("Removing app"));
            } else {
                assert!(state.managed_folders.removal.is_none());
                assert!(state.pending_operation.is_none());
            }
            assert!(
                managed::state(&state.managed_folders.runtime)
                    .pending()
                    .is_none()
            );
            assert!(state.service_runtime.is_none() && state.swarm.is_none());
        }
    }
}

fn removal_binding(app_id: &str) -> AppRegistrationBinding {
    AppRegistrationBinding {
        account_public_key: context().account_id,
        provider_instance: "c".repeat(32),
        app: AppRecord {
            id: app_id.into(),
            display_name: "Browser".into(),
            protocols: vec![],
        },
        registration_revision: "original-registration".into(),
    }
}
fn removal_owner_fixture(app: &str) -> (tempfile::TempDir, Store, Removal) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        directory.path().to_path_buf(),
        context().account_id,
        app.into(),
    )
    .unwrap();
    let expected = removal_binding(app);
    let intent = store.allocate(expected.clone()).unwrap();
    let removal = Removal {
        context: context(),
        app_id: app.into(),
        started: false,
        unregistering: false,
        expected,
        intent: Some(intent),
        recover_only: false,
        job_sequence: 0,
    };
    (directory, store, removal)
}
fn removal_review_parent() -> State {
    let mut state = loaded_parent();
    state.tab = Tab::Apps;
    let binding = removal_binding("org.example.browser");
    state.selected_app = Some(binding.app.id.clone());
    state.snapshot.apps = vec![binding.app];
    empty_removal_history_fixture(&mut state);
    state
}

#[test]
fn cancelled_removal_read_is_retained_and_cannot_reopen_the_modal() {
    let mut state = removal_review_parent();
    let task = prepare_removal(&mut state, "org.example.browser".into());
    assert_eq!(task.units(), 2);
    drop(task); // Never poll the real read future.
    let (request, prepared_result) = prepared_presentation_fixture(&state);
    assert!(!is_quiescent(&state));
    drop(cancel_preparation(&mut state, request.sequence));
    assert_eq!(state.pending_operation, Some("Reviewing integration"));
    assert!(state.managed_folders.preparation.is_some());
    drop(prepared(&mut state, request, Ok(prepared_result)));
    assert!(state.managed_folders.preparation.is_none());
    assert!(state.managed_folders.prepared.is_none());
    assert!(state.modal.is_none());
    assert!(state.pending_operation.is_none());
    assert!(is_quiescent(&state));
    assert_eq!(
        state.status.as_ref().map(|status| status.0.as_str()),
        Some("Integration review cancelled.")
    );
}

#[test]
fn removal_preparation_rejects_registration_and_parent_replacement() {
    for replaced in 0..3 {
        let mut state = removal_review_parent();
        drop(prepare_removal(&mut state, "org.example.browser".into()));
        let (request, result) = prepared_presentation_fixture(&state);
        match replaced {
            0 => state.snapshot.apps[0].display_name = "Replacement registration".into(),
            1 => state.feature_generation += 1,
            _ => state.public_key = "f".repeat(64),
        }
        drop(prepared(&mut state, request, Ok(result)));
        assert!(state.modal.is_none());
        assert!(state.managed_folders.prepared.is_none());
        assert!(state.managed_folders.removal.is_none());
        assert!(
            !managed::state(&state.managed_folders.runtime).application_held("org.example.browser")
        );
    }
}

#[test]
fn retirement_consumes_original_job_callback_after_recovery_policy_changes() {
    let mut state = removal_review_parent();
    let (_directory, store, mut removal) = removal_owner_fixture("org.example.browser");
    removal.unregistering = true;
    removal.job_sequence = 1;
    state.managed_folders.removal_store = Some(store);
    state.managed_folders.removal = Some(removal.clone());
    drop(retire(&mut state));
    assert!(state.managed_folders.removal.as_ref().unwrap().recover_only);
    assert!(
        state
            .managed_folders
            .removal
            .as_ref()
            .unwrap()
            .unregistering
    );
    drop(removed(
        &mut state,
        removal.clone(),
        Err("Lost original reply".into()),
    ));
    let retained = state.managed_folders.removal.as_ref().unwrap();
    assert!(!retained.unregistering);
    assert!(retained.recover_only);
    assert_eq!(retained.expected, removal.expected);
    assert_eq!(retained.intent, removal.intent);
    assert!(
        shutdown_error(&state)
            .unwrap()
            .contains("Lost original reply")
    );
    let mut next = retained.clone();
    next.unregistering = true;
    next.job_sequence += 1;
    state.managed_folders.removal = Some(next.clone());
    drop(removed(
        &mut state,
        removal,
        Err("Duplicate old callback".into()),
    ));
    assert_eq!(state.managed_folders.removal.as_ref(), Some(&next));
}

#[test]
fn original_removal_intent_blocks_fresh_review_of_a_replacement_registration() {
    let mut state = removal_review_parent();
    let (_directory, store, mut removal) = removal_owner_fixture("org.example.browser");
    removal.unregistering = true;
    removal.job_sequence = 1;
    let original = removal.intent.clone();
    state.managed_folders.removal_store = Some(store.clone());
    state.managed_folders.removal = Some(removal.clone());
    drop(removed(&mut state, removal, Err("Reply lost".into())));
    state.snapshot.apps[0].display_name = "Replacement registration".into();
    let retry = prepare_removal(&mut state, "org.example.browser".into());
    drop(retry); // Recovery future is not polled; no transport is started.
    assert!(state.modal.is_none());
    assert!(state.managed_folders.prepared.is_none());
    assert_eq!(
        state.managed_folders.removal.as_ref().unwrap().intent,
        original
    );
    assert_eq!(store.pending().unwrap(), original);
    assert!(state.managed_folders.removal.as_ref().unwrap().recover_only);
}

#[test]
fn separate_same_registration_requests_never_reuse_callback_identity() {
    let mut state = removal_review_parent();
    let (_directory, store, mut original) = removal_owner_fixture("org.example.browser");
    let saved_intent = original.intent.take().unwrap();
    drop(start_removal_job(
        &mut state,
        original.clone(),
        store.clone(),
        true,
        false,
    ));
    let old_callback = state.managed_folders.removal.clone().unwrap();
    state.managed_folders.removal = None;
    drop(start_removal_job(&mut state, original, store, true, false));
    let current = state.managed_folders.removal.clone().unwrap();
    assert_ne!(old_callback.job_sequence, current.job_sequence);
    drop(removed(
        &mut state,
        old_callback,
        Ok(RemovalResult::IntentSaved(saved_intent)),
    ));
    assert_eq!(state.managed_folders.removal.as_ref(), Some(&current));
    assert!(
        state
            .managed_folders
            .removal
            .as_ref()
            .unwrap()
            .intent
            .is_none()
    );
}

#[test]
fn ambiguous_startup_history_retains_scope_and_explicit_retry_barrier() {
    let mut state = removal_review_parent();
    state.managed_folders.scanned_context = None;
    drop(advance_recovery(&mut state));
    let first = state.managed_folders.recovery_request.clone().unwrap();
    drop(recovered(
        &mut state,
        first.clone(),
        Err("Unreadable original journal".into()),
    ));
    assert!(!is_quiescent(&state));
    assert!(removal_needs_retry(&state));
    assert!(!removal_history_ready(&state));
    assert_eq!(
        state.managed_folders.recovery_context.as_ref(),
        Some(&first.context)
    );
    drop(retry_removal(&mut state));
    let next = state.managed_folders.recovery_request.clone().unwrap();
    assert_ne!(next.sequence, first.sequence);
    assert_eq!(next.context, first.context);
    drop(recovered(
        &mut state,
        first,
        Ok(RecoveryBatch {
            pending: None,
            remaining: vec![],
        }),
    ));
    assert_eq!(state.managed_folders.recovery_request.as_ref(), Some(&next));
    drop(recovered(
        &mut state,
        next,
        Ok(RecoveryBatch {
            pending: None,
            remaining: vec![],
        }),
    ));
    assert!(is_quiescent(&state));
    assert!(removal_history_ready(&state));
}

#[tokio::test]
async fn startup_recovers_absent_application_without_a_new_unregister_intent() {
    let (directory, store, original) = removal_owner_fixture("org.example.browser");
    let expected = store.pending().unwrap().unwrap();
    drop(store);
    let mut state = removal_review_parent();
    state.snapshot.apps.clear();
    state.selected_app = None;
    let mut original_context = context();
    original_context.config_dir = directory.path().to_path_buf();
    state.feature_context = Some(original_context.clone());
    state.managed_folders.scanned_context = None;
    drop(advance_recovery(&mut state));
    let request = state.managed_folders.recovery_request.clone().unwrap();
    let batch = read_recovery(request.clone()).await.unwrap();
    assert_eq!(batch.pending.as_ref().unwrap().1, expected);
    let task = recovered(&mut state, request, Ok(batch));
    drop(task); // The SDK reconciliation future is never polled by this discovery test.
    let restored = state.managed_folders.removal.as_ref().unwrap();
    assert_eq!(restored.expected, original.expected);
    assert_eq!(restored.intent.as_ref(), Some(&expected));
    assert_eq!(restored.context, original_context);
    assert!(restored.recover_only);
    assert!(state.modal.is_none());
    assert!(!is_quiescent(&state));
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

fn join_handoff_fixture() -> (tempfile::TempDir, State, Intent) {
    let (directory, store, mut removal) = removal_owner_fixture("org.example.browser");
    removal.context.config_dir = directory.path().into();
    let intent = removal.intent.clone().unwrap();
    let mut state = super::super::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.public_key = removal.context.account_id.clone();
    state.feature_generation = removal.context.generation;
    state.feature_context = Some(removal.context.clone());
    state.managed_folders.removal = Some(removal);
    state.managed_folders.removal_store = Some(store);
    state.managed_folders.removal_error = Some("Original removal reply remains unknown".into());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
    assert!(locally_drained(&state));
    (directory, state, intent)
}

#[test]
fn join_handoff_parks_only_for_parent_retirement_and_preserves_durable_debt() {
    for trigger in 0..3 {
        let (directory, mut state, intent) = join_handoff_fixture();
        assert!(!park_for_provider_stop(&mut state));
        assert!(!state.managed_folders.parked_for_provider_stop);
        assert!(!is_quiescent(&state));
        let original_error = shutdown_error(&state).unwrap().to_owned();
        let mut expected_owner = state.managed_folders.removal.clone().unwrap();
        expected_owner.recover_only = true;
        match trigger {
            0 => state.feature_retirement = Some(super::super::FeatureRetirement::RestartProvider),
            1 => state.logging_out = true,
            _ => state.closing_window = Some(iced::window::Id::unique()),
        }
        assert!(park_for_provider_stop(&mut state));
        assert!(is_quiescent(&state), "only local ownership has drained");
        assert!(removal_unsettled_for_exit(&state));
        assert_eq!(
            removal_recovery_account(&state),
            Some(intent.binding.account_public_key.as_str())
        );
        assert!(
            blocks_native(&state),
            "unresolved removal still blocks new native work"
        );
        assert_eq!(state.managed_folders.removal, Some(expected_owner));
        assert_eq!(shutdown_error(&state), Some(original_error.as_str()));
        let store = state.managed_folders.removal_store.as_ref().unwrap();
        assert_eq!(store.pending().unwrap(), Some(intent.clone()));
        assert!(store.last_terminal().unwrap().is_none());
        // The parked owner retains its real journal lock, not just a UI flag.
        assert!(
            Store::open(
                directory.path().into(),
                intent.binding.account_public_key.clone(),
                intent.binding.app.id.clone()
            )
            .is_err()
        );
        assert!(state.service_runtime.is_none() && state.swarm.is_none());
    }
}

#[test]
fn join_handoff_rejects_active_preparation_recovery_rpc_and_missing_durable_owner() {
    for busy in 0..5 {
        let (_directory, mut state, intent) = join_handoff_fixture();
        state.logging_out = true;
        let current = state.feature_context.clone().unwrap();
        match busy {
            0 => {
                state.managed_folders.preparation = Some(Preparation {
                    context: current,
                    app: intent.binding.app.clone(),
                    sequence: 1,
                })
            }
            1 => {
                state.managed_folders.recovery_request = Some(RecoveryRequest {
                    context: current,
                    sequence: 1,
                    remaining: None,
                })
            }
            2 => {
                state
                    .managed_folders
                    .removal
                    .as_mut()
                    .unwrap()
                    .unregistering = true
            }
            3 => state.managed_folders.removal.as_mut().unwrap().intent = None,
            _ => state.managed_folders.removal_store = None,
        }
        let owner = state.managed_folders.removal.clone();
        assert!(!park_for_provider_stop(&mut state));
        assert!(!state.managed_folders.parked_for_provider_stop);
        assert_eq!(state.managed_folders.removal, owner);
        assert!(!is_quiescent(&state));
        assert!(blocks_native(&state));
        assert!(shutdown_error(&state).unwrap().contains("unknown"));
        if let Some(store) = state.managed_folders.removal_store.as_ref() {
            assert_eq!(store.pending().unwrap(), Some(intent));
        }
    }
}

#[test]
fn join_handoff_rejects_admitted_managed_work_and_unreturned_picker() {
    let (_directory, mut state, intent) = join_handoff_fixture();
    state.closing_window = Some(iced::window::Id::unique());
    let current = state.feature_context.clone().unwrap();
    let mut model = managed::State::default();
    model.set_context(Some(current.clone()));
    let ticket = model.admit(managed::Action::Refresh).unwrap();
    state.managed_folders.runtime = managed::Runtime::fixture_state(model);
    assert!(!park_for_provider_stop(&mut state));
    assert!(!state.managed_folders.parked_for_provider_stop);
    assert!(!is_quiescent(&state));
    // Consume the exact admitted reducer ticket through the actual Runtime.
    // No worker was launched and this does not stand in for a real process join.
    let task = managed::update(
        &mut state.managed_folders.runtime,
        managed::Message::Finished(Box::new(managed::Completion {
            peer: None,
            ticket,
            operation: Ok("Owned fixture completion".into()),
            snapshot: Ok(managed::Snapshot {
                local_reports: Vec::new(),
                account_id: current.account_id.clone(),
                requests: vec![request()],
                attachments: vec![],
                pending_approvals: vec![],
            }),
        })),
        true,
        managed::KnownNativeRoots::Available(vec![]),
    );
    assert_eq!(task.units(), 0);
    drop(task);
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    let (task, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        presentation::Message::Review(current.clone(), request()),
    );
    drop(task);
    assert!(effect.is_none());
    let (task, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        presentation::Message::ChooseFolder(1),
    );
    drop(task);
    let Some(presentation::Effect::ChooseFolder(token)) = effect else {
        panic!("actual picker intent");
    };
    assert!(!park_for_provider_stop(&mut state));
    assert!(!presentation::is_quiescent(&state.managed_folders.ui));
    assert!(!is_quiescent(&state));
    let (task, effect) = presentation::update(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        presentation::Message::FolderChosen(token, Ok(None)),
    );
    drop(task);
    assert!(effect.is_none());
    assert!(park_for_provider_stop(&mut state));
    assert!(is_quiescent(&state));
    assert!(blocks_native(&state));
    assert_eq!(
        state
            .managed_folders
            .removal_store
            .as_ref()
            .unwrap()
            .pending()
            .unwrap(),
        Some(intent)
    );
}

#[test]
fn join_handoff_bind_without_real_provider_cannot_resume_parked_removal() {
    let (_directory, mut state, intent) = join_handoff_fixture();
    state.logging_out = true;
    assert!(park_for_provider_stop(&mut state));
    state.logging_out = false;
    let original = state.managed_folders.removal.clone();
    let current = state.feature_context.clone().unwrap();
    state.logging_out = true;
    assert!(!resume_context_current(&state, &current));
    state.logging_out = false;
    state.feature_generation += 1;
    assert!(!resume_context_current(&state, &current));
    state.feature_generation = current.generation;
    state.public_key = "f".repeat(64);
    assert!(!resume_context_current(&state, &current));
    state.public_key = current.account_id.clone();
    for variation in 0..4 {
        let mut candidate = current.clone();
        match variation {
            0 => {} // Exact metadata is still insufficient without an actual owner.
            1 => candidate.account_id = "f".repeat(64),
            2 => candidate.generation += 1,
            _ => candidate.endpoint.port += 1,
        }
        assert_eq!(resume_context_current(&state, &candidate), variation == 0);
        let task = bind(&mut state, candidate);
        assert_eq!(task.units(), 0);
        drop(task);
        assert!(state.managed_folders.parked_for_provider_stop);
        assert_eq!(state.managed_folders.removal, original);
        assert!(blocks_native(&state));
        assert!(shutdown_error(&state).unwrap().contains("unknown"));
        assert_eq!(
            state
                .managed_folders
                .removal_store
                .as_ref()
                .unwrap()
                .pending()
                .unwrap(),
            Some(intent.clone())
        );
    }
}

#[test]
fn final_removal_receipt_requires_exact_full_account_scan_before_releasing_barrier() {
    let (_directory, mut state, intent) = join_handoff_fixture();
    let current = state.feature_context.clone().unwrap();
    let store = state
        .managed_folders
        .removal_store
        .as_ref()
        .unwrap()
        .clone();
    store.mark_dispatch_requested(&intent.operation_id).unwrap();
    {
        let owner = state.managed_folders.removal.as_mut().unwrap();
        owner.intent = store.pending().unwrap();
        owner.started = true;
        owner.unregistering = true;
        owner.job_sequence = 1;
    }
    let callback = state.managed_folders.removal.clone().unwrap();
    // A synthetic completed operation is written through the actual owned Store.
    // This is a reducer fixture, not evidence of a real Provider/network receipt.
    store
        .record_terminal(AppUnregisterOperationRecord {
            operation_id: intent.operation_id.clone(),
            expected: intent.binding.clone(),
            decision_provider_instance: intent.binding.provider_instance.clone(),
            outcome: AppUnregisterOutcome::Applied,
            closure_basis: None,
        })
        .unwrap();
    store
        .mark_retirement_requested(&intent.operation_id)
        .unwrap();
    let terminal = store
        .finish_retired(&intent.operation_id, RetirementEvidence::Acknowledged)
        .unwrap();
    state.managed_folders.scanned_context = Some(current.clone());
    state.managed_folders.recovery_context = None;
    state.managed_folders.recovery_remaining.clear();
    assert!(state.service_runtime.is_none() && state.swarm.is_none());

    let scheduled = removed(
        &mut state,
        callback,
        Ok(RemovalResult::Terminal(terminal.clone())),
    );
    assert_eq!(
        scheduled.units(),
        1,
        "the final receipt must schedule a full account rescan"
    );
    drop(scheduled); // Do not poll the filesystem discovery future.
    assert!(state.managed_folders.removal.is_none());
    assert!(state.managed_folders.removal_store.is_none());
    assert!(state.managed_folders.scanned_context.is_none());
    assert_eq!(
        state.managed_folders.recovery_context.as_ref(),
        Some(&current)
    );
    let scan = state
        .managed_folders
        .recovery_request
        .clone()
        .expect("exact recovery owner");
    assert_eq!(scan.context, current);
    assert!(
        scan.remaining.is_none(),
        "rescan the account, not only the old in-memory queue"
    );
    assert!(blocks_native(&state));
    assert!(!is_quiescent(&state));
    assert_eq!(store.last_terminal().unwrap(), Some(terminal));
    assert!(removal_unsettled_for_exit(&state));

    let mut stale = scan.clone();
    stale.sequence += 1;
    let ignored = recovered(
        &mut state,
        stale,
        Ok(RecoveryBatch {
            pending: None,
            remaining: vec![],
        }),
    );
    assert_eq!(ignored.units(), 0);
    drop(ignored);
    assert_eq!(state.managed_folders.recovery_request.as_ref(), Some(&scan));
    assert!(blocks_native(&state));

    let complete = recovered(
        &mut state,
        scan,
        Ok(RecoveryBatch {
            pending: None,
            remaining: vec![],
        }),
    );
    assert_eq!(
        complete.units(),
        0,
        "no Provider owner exists to activate managed work"
    );
    drop(complete);
    assert!(state.managed_folders.recovery_request.is_none());
    assert!(state.managed_folders.recovery_context.is_none());
    assert!(state.managed_folders.recovery_remaining.is_empty());
    assert_eq!(
        state.managed_folders.scanned_context.as_ref(),
        Some(&current)
    );
    assert!(!blocks_native(&state));
    assert!(is_quiescent(&state));
    assert!(!removal_unsettled_for_exit(&state));
    assert!(removal_recovery_account(&state).is_none());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

#[test]
fn process_exit_debt_guard_distinguishes_retained_history_from_park_marker() {
    let mut state = super::super::empty_fixture_state::empty_state();
    state.managed_folders.parked_for_provider_stop = true;
    assert!(!removal_unsettled_for_exit(&state));
    state.managed_folders.removal_error = Some("Unresolved history read".into());
    assert!(removal_unsettled_for_exit(&state));
    state.managed_folders.removal_error = None;
    state
        .managed_folders
        .recovery_remaining
        .push("org.example.browser".into());
    assert!(removal_unsettled_for_exit(&state));
    state.managed_folders.recovery_remaining.clear();
    state.managed_folders.recovery_context = Some(context());
    assert!(removal_unsettled_for_exit(&state));
    assert_eq!(
        removal_recovery_account(&state),
        Some(context().account_id.as_str())
    );
    state.managed_folders.recovery_context = None;
    assert!(!removal_unsettled_for_exit(&state));
}

#[test]
fn integration_names_use_only_the_current_account_and_managed_context() {
    let (mut state, _) = pending();
    state.feature_generation = context().generation;
    state.snapshot_loaded = true;
    state.snapshot.local_public_key = context().account_id;
    state.snapshot.apps = vec![AppRecord {
        id: "org.example.browser".into(),
        display_name: "Browser settings".into(),
        protocols: vec![],
    }];
    assert_eq!(
        registered_apps_for_presentation(&state),
        state.snapshot.apps.as_slice()
    );
    state.snapshot.local_public_key = "f".repeat(64);
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.snapshot.local_public_key = context().account_id;
    state.public_key = "f".repeat(64);
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.public_key = context().account_id;
    state.feature_generation += 1;
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.feature_generation = context().generation;
    state.feature_context.as_mut().unwrap().endpoint.port += 1;
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.feature_context = Some(context());
    state.snapshot_loaded = false;
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.snapshot_loaded = true;
    state.snapshot_error = Some("Snapshot unavailable".into());
    assert!(registered_apps_for_presentation(&state).is_empty());
    state.snapshot_error = None;
    assert_eq!(
        registered_apps_for_presentation(&state),
        state.snapshot.apps.as_slice()
    );
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}
