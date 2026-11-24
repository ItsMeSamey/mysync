fn loaded_parent() -> State {
    let (mut state, completion) = pending();
    let mut model = managed::State::default();
    model.set_context(Some(context()));
    let ticket = model.admit(managed::Action::Refresh).unwrap();
    let mut completion = completion;
    completion.ticket = ticket;
    assert!(model.finish(completion).is_none());
    state.managed_folders.runtime = managed::Runtime::fixture_state(model);
    state.feature_generation = context().generation;
    state.snapshot.local_public_key = context().account_id;
    state.snapshot_loaded = true;
    state.tab = Tab::Files;
    state.files_pane = FilesPane::AppFolders;
    presentation::reconcile(
        &mut state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
    );
    state
}

#[test]
fn managed_native_actions_reject_hidden_modal_and_replaced_parent_account() {
    let mut state = loaded_parent();
    let target = presentation::semantic_fixture_target(
        &state.managed_folders.ui,
        managed::state(&state.managed_folders.runtime),
        &presentation::Message::Run(context(), managed::Action::Refresh),
    )
    .unwrap();
    let target = super::super::semantics::Target::ManagedFolders(target);
    assert!(matches!(
        target.clone().resolve(&state),
        Some(Message::ManagedUi(_))
    ));
    state.tab = Tab::Apps;
    assert!(target.clone().resolve(&state).is_none());
    state.tab = Tab::Files;
    state.modal = Some(super::super::Modal::Connect);
    assert!(target.clone().resolve(&state).is_none());
    state.modal = None;
    state.public_key = "f".repeat(64);
    assert!(target.clone().resolve(&state).is_none());
    state.public_key = context().account_id;
    state.feature_generation += 1;
    assert!(target.resolve(&state).is_none());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

#[test]
fn selected_app_folder_launcher_revalidates_registration_and_parent_owner() {
    let mut state = loaded_parent();
    let app = centeral_sdk::protocol::AppRecord {
        id: "org.example.browser".into(),
        display_name: "Browser".into(),
        protocols: vec![],
    };
    state.snapshot.apps = vec![app.clone()];
    state.selected_app = Some(app.id.clone());
    state.tab = Tab::Apps;
    let target =
        super::super::semantics::Target::from_message(&Message::OpenAppFolders(app.id.clone()))
            .unwrap();
    assert!(matches!(
        target.clone().resolve(&state),
        Some(Message::OpenAppFolders(_))
    ));
    state.snapshot_loaded = false;
    assert!(super::super::snapshot_contents_available(&state));
    assert!(target.clone().resolve(&state).is_none());
    assert_eq!(begin_removal(&mut state, app.id.clone()).units(), 0);
    assert!(state.managed_folders.removal.is_none());
    assert!(state.pending_operation.is_none());
    state.snapshot_loaded = true;
    state.snapshot.apps.push(app.clone());
    assert!(target.clone().resolve(&state).is_none());
    state.snapshot.apps.pop();
    state.public_key = "f".repeat(64);
    assert!(target.clone().resolve(&state).is_none());
    state.public_key = context().account_id;
    let action = target.resolve(&state).unwrap();
    drop(super::super::update(&mut state, action));
    assert_eq!(state.tab, Tab::Files);
    assert_eq!(state.files_pane, FilesPane::AppFolders);
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}
