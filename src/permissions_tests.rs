use super::super::{Screen, SocialSelection, Tab};
use super::*;
use centeral_sdk::protocol::{AccountRecord, GroupMember, ResourceKind};

fn state() -> State {
    let mut state = super::super::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.tab = Tab::People;
    state.public_key = "aa".repeat(32);
    state.snapshot.local_public_key = state.public_key.clone();
    state.snapshot_loaded = true;
    state.feature_context = Some(features::Context {
        account_id: state.public_key.clone(),
        generation: 7,
        endpoint: centeral_sdk::Endpoint {
            port: 12345,
            token: "cc".repeat(32),
        },
        config_dir: std::path::PathBuf::new(),
    });
    state.snapshot.groups.push(GroupRecord {
        id: "group".into(),
        name: "Reports".into(),
        created_at: 1,
        members: vec![
            GroupMember {
                public_key: state.public_key.clone(),
                role: GroupRole::Admin,
            },
            GroupMember {
                public_key: "bb".repeat(32),
                role: GroupRole::Member,
            },
        ],
        resources: Vec::new(),
    });
    state.selected_social = Some(SocialSelection::Group("group".into()));
    state
}

#[test]
fn role_click_opens_review_without_starting_mutation_and_cancel_discards_it() {
    let mut state = state();
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
    ));
    assert_eq!(state.modal, Some(Modal::ReviewPermission));
    assert!(state.pending_operation.is_none());
    assert!(state.pending_permission.is_some());
    assert_eq!(state.snapshot.groups[0].members[1].role, GroupRole::Member);
    drop(super::super::update_inner(&mut state, Message::CloseModal));
    assert!(state.pending_permission.is_none());
    assert!(state.modal.is_none());
}

#[test]
fn stale_confirmation_token_cannot_apply_reopened_review() {
    let mut state = state();
    let action = || Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator);
    drop(open(&mut state, action()));
    let old = state.pending_permission.as_ref().unwrap().id;
    drop(super::super::update_inner(&mut state, Message::CloseModal));
    drop(open(&mut state, action()));
    assert_ne!(state.pending_permission.as_ref().unwrap().id, old);
    drop(confirm(&mut state, old));
    assert!(state.pending_operation.is_none());
    assert_eq!(state.modal, Some(Modal::ReviewPermission));
}

#[test]
fn changed_group_scope_or_provider_generation_cannot_confirm() {
    let mut state = state();
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
    ));
    let review = state.pending_permission.clone().unwrap();
    state.snapshot.groups[0].resources.push(ResourceKey {
        app_id: "app".into(),
        resource_id: "added".into(),
    });
    drop(confirm(&mut state, review.id));
    assert!(state.pending_operation.is_none());
    assert!(
        state
            .modal_error
            .as_deref()
            .unwrap()
            .contains("resources changed")
    );
    state.snapshot.groups[0] = review.group.clone();
    state.feature_context.as_mut().unwrap().generation += 1;
    assert!(!review.current(&state));
    drop(confirm(&mut state, review.id));
    assert!(state.pending_operation.is_none());
}

#[test]
fn resource_review_rejects_same_id_replacement_and_discloses_group_scope() {
    let mut state = state();
    let resource = ResourceRecord {
        key: ResourceKey {
            app_id: "app".into(),
            resource_id: "folder".into(),
        },
        display_name: "Shared folder".into(),
        kind: ResourceKind::Hyperdrive,
        public_key: "dd".repeat(32),
        metadata: Default::default(),
    };
    state.snapshot.resources.push(resource.clone());
    let review = Review {
        id: 1,
        group: state.snapshot.groups[0].clone(),
        change: Change::Resource {
            resource,
            share: true,
        },
        provider: state.feature_context.clone().unwrap(),
        details_expanded: false,
    };
    assert!(review.validate(&state.snapshot).is_ok());
    let summary = folder_summary(&review, &[]).unwrap();
    assert_eq!(summary.subject, "Shared folder");
    assert_eq!(summary.application, "app");
    assert!(summary.roles.contains("1 Read & write") && summary.roles.contains("1 Admin"));
    assert!(summary.effect.contains("Future members"));
    assert_eq!(apply_label(&review), "Grant access");
    let mut removal = review.clone();
    if let Change::Resource { share, .. } = &mut removal.change {
        *share = false;
    }
    let removal_summary = folder_summary(&removal, &[]).unwrap();
    assert_eq!(apply_label(&removal), "Remove group access");
    assert!(
        removal_summary
            .effect
            .contains("Other grants may still allow access")
    );
    assert!(
        removal_summary
            .effect
            .contains("copies already received remain")
    );
    state.feature_generation = review.provider.generation;
    state.modal = Some(Modal::ReviewPermission);
    state.pending_permission = Some(review.clone());
    assert!(can_toggle_folder_details(&state, 1, false));
    drop(toggle_folder_details(&mut state, 1, false));
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(true)
    );
    assert!(
        !can_toggle_folder_details(&state, 1, false),
        "stale expanded state cannot replay"
    );
    state.feature_generation += 1;
    assert!(!can_toggle_folder_details(&state, 1, true));
    state.feature_generation -= 1;
    state.public_key = "ee".repeat(32);
    assert!(!can_toggle_folder_details(&state, 1, true));
    state.public_key = review.provider.account_id.clone();
    let details = review.details();
    assert!(details.contains("Future members"));
    assert!(details.contains("Other groups can grant additional access"));
    assert!(details.contains(&"dd".repeat(32)));
    state.snapshot.resources[0].public_key = "ee".repeat(32);
    assert!(review.validate(&state.snapshot).is_err());
    assert!(
        !can_toggle_folder_details(&state, 1, true),
        "same-ID replacement rejects queued toggle"
    );
}

#[test]
fn adding_person_is_read_only_and_requires_current_connected_account() {
    let mut state = state();
    let account = "dd".repeat(32);
    state.snapshot.people.push(AccountRecord {
        public_key: account.clone(),
        display_name: Some("Reader".into()),
        status: ConnectionStatus::Connected,
        connected_at: Some(1),
    });
    drop(open(
        &mut state,
        Message::SetGroupMember("group".into(), account, true),
    ));
    let review = state.pending_permission.as_ref().unwrap();
    assert!(review.details().contains("Add with Read only access"));
    assert!(review.validate(&state.snapshot).is_ok());
    state.snapshot.people.clear();
    assert!(
        state
            .pending_permission
            .as_ref()
            .unwrap()
            .validate(&state.snapshot)
            .is_err()
    );
    assert!(state.pending_operation.is_none());
}

#[test]
fn duplicate_admin_or_self_demotion_cannot_create_review() {
    let mut state = state();
    let local = state.public_key.clone();
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), local, GroupRole::Spectator),
    ));
    assert!(state.pending_permission.is_none());
    let mut duplicate = state.snapshot.groups[0].members[0].clone();
    duplicate.public_key = duplicate.public_key.to_uppercase();
    state.snapshot.groups[0].members.push(duplicate);
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
    ));
    assert!(state.pending_permission.is_none());
}

#[test]
fn deferred_close_waits_for_actual_permission_completion() {
    let mut state = state();
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
    ));
    let id = state.pending_permission.as_ref().unwrap().id;
    state.pending_operation = Some("Updating reviewed access");
    let provider = state.feature_context.clone();
    let window = iced::window::Id::unique();
    drop(super::super::update_inner(
        &mut state,
        Message::WindowCloseRequested(window),
    ));
    assert_eq!(state.permission_close_window, Some(window));
    assert!(state.closing_window.is_none());
    assert_eq!(state.feature_context, provider);
    assert_eq!(state.pending_operation, Some("Updating reviewed access"));
    drop(super::super::update_inner(
        &mut state,
        Message::PermissionFinished {
            id: id + 1,
            result: Ok("stale".into()),
        },
    ));
    assert!(state.closing_window.is_none());
    assert_eq!(state.pending_operation, Some("Updating reviewed access"));
    drop(super::super::update_inner(
        &mut state,
        Message::PermissionFinished {
            id,
            result: Ok("Access updated".into()),
        },
    ));
    assert_eq!(state.closing_window, Some(window));
    assert!(state.permission_close_window.is_none());
    assert!(state.pending_permission.is_none());
}

#[test]
fn unknown_permission_result_pauses_close_and_retry_requires_accepted_refresh() {
    let mut state = state();
    drop(open(
        &mut state,
        Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
    ));
    let id = state.pending_permission.as_ref().unwrap().id;
    let original = state.snapshot.clone();
    state.pending_operation = Some("Updating reviewed access");
    let window = iced::window::Id::unique();
    drop(super::super::update_inner(
        &mut state,
        Message::WindowCloseRequested(window),
    ));
    drop(super::super::update_inner(
        &mut state,
        Message::PermissionFinished {
            id,
            result: Err("Reply lost after sending".into()),
        },
    ));
    assert!(state.closing_window.is_none());
    assert!(state.permission_close_window.is_none());
    assert_eq!(state.modal, Some(Modal::ReviewPermission));
    assert!(
        state
            .modal_error
            .as_deref()
            .unwrap()
            .contains("Reply lost after sending")
    );
    assert!(!state.snapshot_loaded);
    assert!(!can_confirm(&state, id));
    drop(confirm(&mut state, id));
    assert!(state.pending_operation.is_none());
    assert!(
        state
            .modal_error
            .as_deref()
            .unwrap()
            .contains("Reply lost after sending")
    );
    let request = state
        .snapshot_request
        .clone()
        .expect("ordinary refresh is retained");
    drop(super::super::update_inner(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(original),
        },
    ));
    assert!(can_confirm(&state, id));
    // A refreshed committed result cannot be replayed even if its reply was lost.
    state.snapshot.groups[0].members[1].role = GroupRole::Spectator;
    assert!(!can_confirm(&state, id));
}

// Presentation-only metadata: no approved capability, engine, files or SDK client.
fn folder_intent_projection(state: &State) -> FolderIntent {
    use centeral_sdk::managed_sync::{
        ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncMode, ManagedSyncOperationId,
        ManagedSyncRequestRecord, ManagedSyncStatus,
    };
    let set_id = "12".repeat(16);
    let app = "org.example.folder-access".to_string();
    let request = ManagedSyncRequestRecord {
        app_id: app.clone(),
        operation_id: ManagedSyncOperationId {
            namespace: "23".repeat(16),
            sequence: 1,
        },
        intent: ManagedSyncIntent {
            expected_account: state.public_key.clone(),
            descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                set_id: set_id.clone(),
                name: "Reports".into(),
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
                    app_id: app.clone(),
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
            suggested_name: "Reports".into(),
        },
        revision: 2,
        status: ManagedSyncStatus::Approved,
        attachment_id: Some("34".repeat(16)),
        selected_mode: Some(ManagedSyncMode::SendReceive),
    };
    FolderIntent {
        provider: state.feature_context.clone().unwrap(),
        attachment: features::managed::Attachment {
            id: request.attachment_id.clone().unwrap(),
            revision: request.revision,
            account_id: state.public_key.clone(),
            application_id: app.clone(),
            application_name: app,
            sync_point_id: set_id,
            local_root: "/unused/folder-access-projection".into(),
            mode: centeralsync_core::SyncMode::SendReceive,
            enabled: true,
            stopped: false,
            needs_review: false,
            set: None,
            last_result: None,
            last_completed_sync_ms: None,
        },
        request,
        group: state.snapshot.groups[0].clone(),
        share: true,
    }
}

#[test]
fn folder_bundle_review_rejects_partial_replaced_ambiguous_and_revised_metadata() {
    let state = state();
    let intent = folder_intent_projection(&state);
    let original = intent.request.intent.expected_bundle.clone();
    assert!(intent.validate_bundle(&original).is_ok());
    assert_eq!(intent.expected_resources().len(), 3);
    for index in 0..3 {
        let mut rows = original.clone();
        rows.remove(index);
        assert!(intent.validate_bundle(&rows).is_err());
        let mut rows = original.clone();
        rows[index].public_key = "ff".repeat(32);
        assert!(intent.validate_bundle(&rows).is_err());
        let mut rows = original.clone();
        rows.push(rows[index].clone());
        assert!(intent.validate_bundle(&rows).is_err());
    }
    let mut changed = intent.clone();
    changed.request.revision += 1;
    assert!(changed.validate_bundle(&original).is_err());
    let mut changed = intent.clone();
    changed.request.selected_mode = Some(centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly);
    assert!(changed.validate_bundle(&original).is_err());
    let mut changed = intent;
    changed.request.intent.expected_bundle[0]
        .metadata
        .insert("application.changed".into(), "yes".into());
    assert!(changed.validate_bundle(&original).is_err());
}

#[test]
fn permission_completion_after_provider_retirement_releases_exact_job_and_preserves_unknown() {
    for purpose in [
        super::super::FeatureRetirement::RestartProvider,
        super::super::FeatureRetirement::ExitAccount,
    ] {
        let mut state = state();
        // No real runtime or account logout is dispatched by this owner-drain fixture.
        assert!(state.service_runtime.is_none());
        assert!(!state.logging_out);
        drop(open(
            &mut state,
            Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
        ));
        let id = state.pending_permission.as_ref().unwrap().id;
        state.pending_operation = Some(APPLYING_ACCESS);
        state.feature_context = None;
        state.feature_retirement = Some(purpose);
        assert_eq!(
            super::super::continue_feature_retirement(&mut state).units(),
            0
        );
        drop(finish(&mut state, id + 1, Err("Wrong completion".into())));
        assert_eq!(state.pending_operation, Some(APPLYING_ACCESS));
        assert!(state.feature_retirement.is_some());
        drop(finish(
            &mut state,
            id,
            Err("Reply lost after sending".into()),
        ));
        assert!(state.pending_operation.is_none());
        assert!(state.pending_permission.is_none());
        assert!(state.feature_retirement.is_none());
        assert!(state.modal.is_none());
        assert!(state.modal_error.is_none());
        assert!(
            state
                .feature_shutdown_report
                .as_deref()
                .unwrap()
                .contains("Reply lost after sending")
        );
    }
}

#[test]
fn old_permission_completion_cannot_consume_a_newer_admitted_review() {
    let mut state = state();
    let action = || Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator);
    drop(open(&mut state, action()));
    let old = state.pending_permission.as_ref().unwrap().id;
    drop(super::super::update_inner(&mut state, Message::CloseModal));
    drop(open(&mut state, action()));
    let current = state.pending_permission.clone();
    state.pending_operation = Some(APPLYING_ACCESS);
    drop(finish(&mut state, old, Ok("Old result".into())));
    assert_eq!(state.pending_permission, current);
    assert_eq!(state.pending_operation, Some(APPLYING_ACCESS));
}

#[test]
fn cancelled_folder_read_remains_owned_until_exact_completion_and_never_reopens() {
    let mut state = state();
    let intent = folder_intent_projection(&state);
    state.folder_permission_preparation = Some(FolderPreparation {
        id: 9,
        intent,
        cancelled: false,
    });
    state.pending_operation = Some(PREPARING_FOLDER);
    state.modal = Some(Modal::ReviewPermission);
    drop(cancel_folder_preparation(&mut state));
    assert!(
        state
            .folder_permission_preparation
            .as_ref()
            .unwrap()
            .cancelled
    );
    assert_eq!(state.pending_operation, Some(PREPARING_FOLDER));
    drop(folder_prepared(&mut state, 8, Err("Unrelated read".into())));
    assert!(state.folder_permission_preparation.is_some());
    state.feature_context = None;
    let before = state.status.clone();
    drop(folder_prepared(
        &mut state,
        9,
        Err("Cancelled read returned".into()),
    ));
    assert!(state.folder_permission_preparation.is_none());
    assert!(state.pending_operation.is_none());
    assert!(state.pending_permission.is_none());
    assert!(state.modal.is_none());
    assert_eq!(state.status, before);
}

#[tokio::test]
async fn consumed_folder_review_cannot_retry_an_unknown_mutation() {
    let mut state = state();
    let intent = folder_intent_projection(&state);
    let mut review = folder_review(
        9,
        intent.clone(),
        GroupAccessSnapshot {
            group: intent.group.clone(),
            revision: "projection".into(),
        },
        None,
    );
    let Change::FolderBundle(folder) = &mut review.change else {
        panic!("folder variant")
    };
    folder.consumed = true;
    state.pending_permission = Some(review);
    state.pending_operation = Some(APPLYING_ACCESS);
    state.modal = Some(Modal::ReviewPermission);
    drop(finish(
        &mut state,
        9,
        Err("Reply lost after dispatch".into()),
    ));
    assert!(state.pending_operation.is_none());
    let retained = state.pending_permission.clone().unwrap();
    assert!(retained.details().contains("This review has been used"));
    assert!(!can_confirm(&state, 9));
    let result = apply(retained).await;
    assert!(result.unwrap_err().contains("already been used"));
}

#[test]
fn folder_details_toggle_is_exact_review_state_and_never_enables_projection_apply() {
    let mut state = state();
    let intent = folder_intent_projection(&state);
    // Model the same current attachment/access projection used by the visible review.
    state.tab = Tab::Files;
    state.files_pane = super::super::FilesPane::AppFolders;
    state.feature_generation = intent.provider.generation;
    state.snapshot.resources = intent.request.intent.expected_bundle.clone();
    let mut model = features::managed::State::default();
    model.set_context(Some(intent.provider.clone()));
    let ticket = model.admit(features::managed::Action::Refresh).unwrap();
    assert!(
        model
            .finish(features::managed::Completion {
                peer: None,
                ticket,
                operation: Ok("Owned presentation snapshot".into()),
                snapshot: Ok(features::managed::Snapshot {
                    local_reports: Vec::new(),
                    account_id: state.public_key.clone(),
                    requests: vec![intent.request.clone()],
                    attachments: vec![intent.attachment.clone()],
                    pending_approvals: vec![],
                }),
            })
            .is_none()
    );
    state.managed_folders.runtime = features::managed::Runtime::fixture_state(model);
    features::managed_files_view::reconcile(
        &mut state.managed_folders.ui,
        features::managed::state(&state.managed_folders.runtime),
    );
    super::super::managed_app::reconcile_access(&mut state);
    let review = folder_presentation_fixture(
        19,
        intent.clone(),
        GroupAccessSnapshot {
            group: intent.group.clone(),
            revision: "presentation-only".into(),
        },
    );
    let summary = folder_summary(&review, &[]).unwrap();
    assert!(summary.subject.contains("Reports"));
    assert_eq!(
        summary.scope.as_deref(),
        Some(
            "Applies to this folder's files and sync records. This does not start sync, change its direction, or delete local files."
        )
    );
    assert!(
        !summary
            .subject
            .contains(&intent.request.intent.expected_bundle[0].public_key)
    );
    assert!(
        review
            .details()
            .contains(&intent.request.intent.expected_bundle[0].public_key)
    );
    state.pending_permission = Some(review);
    state.modal = Some(Modal::ReviewPermission);
    assert!(!can_confirm(&state, 19));
    assert!(can_toggle_folder_details(&state, 19, false));
    drop(toggle_folder_details(&mut state, 18, false));
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(false)
    );
    drop(toggle_folder_details(&mut state, 19, false));
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(true)
    );
    drop(toggle_folder_details(&mut state, 19, false));
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(true)
    );
    state.snapshot.groups[0].name = "Changed while reviewing".into();
    assert!(!can_toggle_folder_details(&state, 19, true));
    assert!(!visible_details_expanded(
        &state,
        state.pending_permission.as_ref().unwrap()
    ));
    reconcile_details(&mut state);
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(false)
    );
    assert!(!can_confirm(&state, 19));
    state.feature_context.as_mut().unwrap().generation += 1;
    assert!(!can_toggle_folder_details(&state, 19, true));
    drop(toggle_folder_details(&mut state, 19, true));
    assert_eq!(
        folder_details_expanded(state.pending_permission.as_ref().unwrap()),
        Some(false)
    );
}

#[test]
fn closing_during_folder_preparation_waits_for_joined_read_before_normal_close() {
    let mut state = state();
    assert!(!state.logging_out);
    assert!(state.service_runtime.is_none());
    let intent = folder_intent_projection(&state);
    state.folder_permission_preparation = Some(FolderPreparation {
        id: 21,
        intent,
        cancelled: false,
    });
    state.pending_operation = Some(PREPARING_FOLDER);
    state.modal = Some(Modal::ReviewPermission);
    let window = iced::window::Id::unique();
    assert!(defer_close(&mut state, window));
    assert_eq!(state.permission_close_window, Some(window));
    assert!(state.closing_window.is_none());
    assert!(
        state
            .folder_permission_preparation
            .as_ref()
            .unwrap()
            .cancelled
    );
    drop(folder_prepared(&mut state, 20, Err("Other read".into())));
    assert!(state.closing_window.is_none());
    assert_eq!(state.pending_operation, Some(PREPARING_FOLDER));
    assert!(has_pending_owner(&state));
    drop(folder_prepared(
        &mut state,
        21,
        Err("Read finished after close request".into()),
    ));
    assert!(state.folder_permission_preparation.is_none());
    // The read owner is gone; the ordinary close now owns the pending marker.
    assert_eq!(state.pending_operation, Some("Closing provider"));
    assert!(!has_pending_owner(&state));
    assert!(state.permission_close_window.is_none());
    assert_eq!(state.closing_window, Some(window));
}

// Real owned local Provider + public SDK;
// no swarm, remote peer, native UI, managed sync cycle, or production profile.
const FOLDER_PERMISSION_APP: &str = "org.example.centeral.folder-permission-fixture";
const FOLDER_PERMISSION_SET: &str = "7819a510dcce4ad0b18bfca20d459bde";

fn folder_permission_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

// Projection of an actual approved Provider receipt for the permission UI only.
// This does not claim the managed filesystem registry attached or synced a root.
fn folder_permission_attachment(
    provider: &features::Context,
    approved: &centeral_sdk::managed_sync::ManagedSyncRequestRecord,
    root: std::path::PathBuf,
) -> features::managed::Attachment {
    features::managed::Attachment {
        id: approved
            .attachment_id
            .clone()
            .expect("actual approved attachment ID"),
        revision: approved.revision,
        account_id: provider.account_id.clone(),
        application_id: approved.app_id.clone(),
        application_name: "Owned folder permission fixture".into(),
        sync_point_id: approved.intent.descriptor.set_id().into(),
        local_root: root,
        mode: centeralsync_core::SyncMode::ReceiveOnly,
        enabled: true,
        stopped: false,
        needs_review: false,
        set: None,
        last_result: None,
        last_completed_sync_ms: None,
    }
}

async fn folder_permission_exercise(
    root: &std::path::Path,
    provider: &centeral::service::ServiceRuntime,
) -> Result<(), String> {
    use centeral_sdk::managed_sync::{
        ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncMode, ManagedSyncOperationId,
        ManagedSyncStatus,
    };
    let endpoint: centeral_sdk::Endpoint = serde_json::from_slice(
        &std::fs::read(root.join("endpoint.json")).map_err(folder_permission_error)?,
    )
    .map_err(folder_permission_error)?;
    let client = centeral_sdk::Client::connect_to_endpoint(FOLDER_PERMISSION_APP, endpoint.clone())
        .await
        .map_err(folder_permission_error)?;
    let (account, _) = client.identity().await.map_err(folder_permission_error)?;
    assert_eq!(account, "ab".repeat(32));
    let _registered = client
        .register_app("Owned folder permission fixture", vec![])
        .await
        .map_err(folder_permission_error)?;
    let mut bundle = Vec::new();
    for (suffix, kind) in [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ] {
        bundle.push(
            client
                .register_resource(
                    format!("sync/{FOLDER_PERMISSION_SET}/{suffix}"),
                    suffix,
                    kind,
                    std::collections::BTreeMap::from([
                        ("centeralsync.set_id".into(), FOLDER_PERMISSION_SET.into()),
                        ("centeralsync.alpha".into(), "true".into()),
                    ]),
                )
                .await
                .map_err(folder_permission_error)?,
        );
    }
    let unrelated = client
        .register_resource(
            "unrelated",
            "Owned unrelated resource",
            ResourceKind::KeyValue,
            std::collections::BTreeMap::new(),
        )
        .await
        .map_err(folder_permission_error)?;
    let pending = client
        .request_managed_folder_sync(
            ManagedSyncOperationId {
                namespace: "71".repeat(16),
                sequence: 1,
            },
            ManagedSyncIntent {
                expected_account: account.clone(),
                descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                    set_id: FOLDER_PERMISSION_SET.into(),
                    name: "Owned shared folder".into(),
                },
                expected_bundle: bundle.clone(),
                suggested_name: "Owned shared folder".into(),
            },
        )
        .await
        .map_err(folder_permission_error)?;
    assert_eq!(pending.status, ManagedSyncStatus::Pending);
    let controller = provider.managed_sync_controller();
    let lease = controller
        .approve(&pending, "82".repeat(16), ManagedSyncMode::ReceiveOnly)
        .await
        .map_err(|_| "actual owned approval failed".to_owned())?;
    let approved = lease.record().clone();
    assert_eq!(approved.status, ManagedSyncStatus::Approved);
    assert_eq!(approved.selected_mode, Some(ManagedSyncMode::ReceiveOnly));
    assert_eq!(
        client
            .managed_folder_sync(approved.operation_id.clone())
            .await
            .map_err(folder_permission_error)?,
        Some(approved.clone())
    );
    let owned_root = root.join("owned-folder");
    std::fs::create_dir(&owned_root).map_err(folder_permission_error)?;
    let context = features::Context {
        account_id: account.clone(),
        generation: 1,
        endpoint,
        config_dir: root.join("provider"),
    };
    let group = client
        .create_group("Owned folder access group")
        .await
        .map_err(folder_permission_error)?;
    let independent = client
        .create_group("Unrelated owned group")
        .await
        .map_err(folder_permission_error)?;
    client
        .share_resource(&independent.id, &unrelated.key.resource_id)
        .await
        .map_err(folder_permission_error)?;
    let independent_before = client
        .group_access_snapshot(&independent.id)
        .await
        .map_err(folder_permission_error)?;
    let mut intent = FolderIntent {
        provider: context.clone(),
        attachment: folder_permission_attachment(&context, &approved, owned_root),
        request: approved,
        group: group.clone(),
        share: true,
    };
    let expected = intent.expected_resources();
    assert_eq!(expected.len(), 3);
    let keys = bundle
        .iter()
        .map(|record| record.key.clone())
        .collect::<Vec<_>>();

    // A genuine intervening group mutation makes both the prepared UI review
    // and the atomic SDK revision stale. Neither may grant a partial bundle.
    let stale_review = prepare_folder_read(1, intent.clone()).await?;
    let before = client
        .group_access_snapshot(&group.id)
        .await
        .map_err(folder_permission_error)?;
    client
        .share_resource(&group.id, &unrelated.key.resource_id)
        .await
        .map_err(folder_permission_error)?;
    let changed = client
        .group_access_snapshot(&group.id)
        .await
        .map_err(folder_permission_error)?;
    assert_ne!(before.revision, changed.revision);
    assert!(apply(stale_review).await.is_err());
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        changed
    );
    assert!(
        client
            .share_resources_if_current(&group.id, &before.revision, &expected)
            .await
            .is_err()
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        changed
    );
    client
        .unshare_resource(&group.id, &unrelated.key.resource_id)
        .await
        .map_err(folder_permission_error)?;

    // The first two identities are valid; the last is deliberately mismatched
    // to a different real resource. This tests the actual atomic CAS rejection,
    // not a resource-recreation flow unavailable in the public SDK.
    let empty = client
        .group_access_snapshot(&group.id)
        .await
        .map_err(folder_permission_error)?;
    let mut stale_resources = expected.clone();
    assert_ne!(stale_resources[2].expected_public_key, unrelated.public_key);
    stale_resources[2].expected_public_key = unrelated.public_key.clone();
    assert!(
        client
            .share_resources_if_current(&group.id, &empty.revision, &stale_resources)
            .await
            .is_err()
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        empty
    );

    intent.group = empty.group;
    let grant = prepare_folder_read(2, intent.clone()).await?;
    assert!(
        matches!(&grant.change, Change::FolderBundle(folder) if folder.client.is_some() && !folder.consumed)
    );
    apply(grant.clone()).await?;
    let shared = client
        .group_access_snapshot(&group.id)
        .await
        .map_err(folder_permission_error)?;
    assert_eq!(shared.group.resources.len(), 3);
    for key in &keys {
        assert!(shared.group.resources.contains(key));
    }
    assert!(
        apply(grant).await.is_err(),
        "successful old review must not be blindly replayed"
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        shared
    );

    assert!(
        client
            .unshare_resources_if_current(&group.id, &shared.revision, &stale_resources)
            .await
            .is_err()
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        shared
    );
    // Stale group CAS also cannot revoke part of a currently shared bundle.
    assert!(
        client
            .unshare_resources_if_current(&group.id, &empty.revision, &expected)
            .await
            .is_err()
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        shared
    );
    intent.group = shared.group;
    intent.share = false;
    let revoke = prepare_folder_read(3, intent).await?;
    apply(revoke.clone()).await?;
    let unshared = client
        .group_access_snapshot(&group.id)
        .await
        .map_err(folder_permission_error)?;
    assert!(unshared.group.resources.is_empty());
    assert!(
        apply(revoke).await.is_err(),
        "old revoke review requires a new explicit review"
    );
    assert_eq!(
        client
            .group_access_snapshot(&group.id)
            .await
            .map_err(folder_permission_error)?,
        unshared
    );
    assert_eq!(
        client
            .group_access_snapshot(&independent.id)
            .await
            .map_err(folder_permission_error)?,
        independent_before
    );
    assert_eq!(
        client
            .list_resources()
            .await
            .map_err(folder_permission_error)?
            .len(),
        4
    );
    drop(lease); // No begin_cycle/executor was called; cleanup below stops the real approval.
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn folder_bundle_real_provider_grants_revokes_and_rejects_stale_review_without_partial_change()
 {
    use futures::FutureExt as _;
    use std::panic::AssertUnwindSafe;
    use std::time::Duration;
    let mut directory = Some(tempfile::tempdir().expect("owned permission fixture"));
    let root = directory.as_ref().unwrap().path().canonicalize().unwrap();
    let endpoint = root.join("endpoint.json");
    // Startup is awaited once, preserving the original owner. Cancelling it to
    // simulate a deadline would introduce an untracked partial-start outcome.
    let provider = match centeral::service::start_with_identity_at(
        root.join("provider"),
        None,
        Some("ab".repeat(32)),
        &endpoint,
    )
    .await
    {
        Ok(provider) => provider,
        Err(error) => {
            let retained = directory.take().unwrap().keep();
            panic!(
                "owned Provider startup failed; retained {}: {error}",
                retained.display()
            );
        }
    };
    let outcome = AssertUnwindSafe(tokio::time::timeout(
        Duration::from_secs(60),
        folder_permission_exercise(&root, &provider),
    ))
    .catch_unwind()
    .await;
    // Catch assertion failures before cleanup; never replace the original panic
    // with a successful Stop or erase evidence when ordinary closure is unknown.
    let stopping = tokio::time::timeout(Duration::from_secs(20), async {
        let controller = provider.managed_sync_controller();
        let records = controller
            .list_requests(None, 16)
            .await
            .map_err(|_| "owned approval list failed".to_owned())?;
        for record in records {
            if record.app_id == FOLDER_PERMISSION_APP
                && matches!(
                    record.status,
                    centeral_sdk::managed_sync::ManagedSyncStatus::Approved
                        | centeral_sdk::managed_sync::ManagedSyncStatus::Paused
                        | centeral_sdk::managed_sync::ManagedSyncStatus::Pausing
                        | centeral_sdk::managed_sync::ManagedSyncStatus::Stopping
                        | centeral_sdk::managed_sync::ManagedSyncStatus::NeedsReview
                )
            {
                let stopped = controller
                    .stop(&record)
                    .await
                    .map_err(|_| "owned approved request did not stop".to_owned())?;
                if stopped.status != centeral_sdk::managed_sync::ManagedSyncStatus::Stopped {
                    return Err("owned request remains nonterminal".to_owned());
                }
            }
        }
        Ok::<(), String>(())
    })
    .await;
    let shutdown = tokio::time::timeout(Duration::from_secs(30), provider.clone().shutdown()).await;
    let ipc_finished = provider.is_ipc_finished();
    let endpoint_absent = !endpoint.exists();
    let closed =
        matches!(&stopping, Ok(Ok(()))) && shutdown.is_ok() && ipc_finished && endpoint_absent;
    let passed = matches!(&outcome, Ok(Ok(Ok(()))));
    if !closed || !passed {
        let receipt = serde_json::json!({
            "body_passed": passed, "stop": format!("{stopping:?}"),
            "shutdown_returned": shutdown.is_ok(), "ipc_finished": ipc_finished,
            "endpoint_absent": endpoint_absent, "retirement_id": provider.retirement_id(),
        });
        let _ = std::fs::write(
            root.join("permission-fixture-closure.json"),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        );
        let retained = directory.take().unwrap().keep();
        eprintln!(
            "owned folder permission fixture retained {}; closure_confirmed={closed}",
            retained.display()
        );
    }
    drop(provider);
    match outcome {
        Err(original) => std::panic::resume_unwind(original),
        Ok(Err(_)) => {
            panic!("owned folder permission body deadline exceeded; closure_confirmed={closed}")
        }
        Ok(Ok(Err(error))) => {
            panic!("owned folder permission exercise failed: {error}; closure_confirmed={closed}")
        }
        Ok(Ok(Ok(()))) => assert!(
            closed,
            "owned Provider closure unconfirmed; Stop={stopping:?}"
        ),
    }
}

#[test]
fn deferred_permission_close_survives_provider_restart_and_unknown_result_pauses() {
    for confirmed in [true, false] {
        let mut state = state();
        // Exercise actual reducer ordering without starting an SDK operation or
        // a Provider. Returned tasks stay unpolled; no account logout is allowed.
        assert!(state.service_runtime.is_none());
        assert!(!state.logging_out);
        drop(open(
            &mut state,
            Message::SetGroupRole("group".into(), "bb".repeat(32), GroupRole::Spectator),
        ));
        let id = state.pending_permission.as_ref().unwrap().id;
        state.pending_operation = Some(APPLYING_ACCESS);
        let window = iced::window::Id::unique();
        drop(super::super::update_inner(
            &mut state,
            Message::WindowCloseRequested(window),
        ));
        assert_eq!(state.permission_close_window, Some(window));
        assert!(state.closing_window.is_none());
        drop(super::super::begin_feature_retirement(
            &mut state,
            super::super::FeatureRetirement::RestartProvider,
        ));
        assert!(state.feature_context.is_none());
        assert_eq!(
            state.feature_retirement,
            Some(super::super::FeatureRetirement::RestartProvider)
        );
        assert!(state.service_startup.is_none());
        drop(finish(
            &mut state,
            id + 1,
            Ok("Unrelated completion".into()),
        ));
        assert_eq!(state.permission_close_window, Some(window));
        assert_eq!(state.pending_operation, Some(APPLYING_ACCESS));
        assert!(state.closing_window.is_none());
        drop(finish(
            &mut state,
            id,
            if confirmed {
                Ok("Actual completion".into())
            } else {
                Err("Reply lost after sending".into())
            },
        ));
        assert!(state.permission_close_window.is_none());
        assert!(state.pending_permission.is_none());
        if confirmed {
            assert_eq!(state.closing_window, Some(window));
            assert!(
                state.service_startup.is_none(),
                "normal close must preempt restart"
            );
            assert_ne!(
                state.feature_retirement,
                Some(super::super::FeatureRetirement::RestartProvider)
            );
            assert!(
                !state
                    .status
                    .as_ref()
                    .is_some_and(|(text, _)| text == "Actual completion")
            );
        } else {
            assert!(state.closing_window.is_none());
            assert!(state.pending_operation.is_none());
            let (message, success) = state.status.as_ref().expect("visible paused-close result");
            assert!(!success);
            assert!(message.contains("closing paused"));
            assert!(message.contains("Reply lost after sending"));
            let report = state.feature_shutdown_report.as_deref().unwrap();
            assert!(report.contains("closing paused"));
            assert!(report.contains("Reply lost after sending"));
        }
    }
}
