//! Reducer-only presentation regressions. No executor, approval capability or RPC runs.
use super::super::managed::{Completion, Snapshot, Ticket};
use super::*;
use centeral_sdk::managed_sync::{
    ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId,
};
use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};

pub(super) fn context(generation: u64) -> Context {
    Context {
        account_id: "a".repeat(64),
        generation,
        endpoint: centeral_sdk::Endpoint {
            port: 32123,
            token: "b".repeat(64),
        },
        config_dir: "/owned/provider".into(),
    }
}
pub(super) fn request() -> ManagedSyncRequestRecord {
    let set_id = "c".repeat(32);
    ManagedSyncRequestRecord {
        app_id: "org.example.browser".into(),
        operation_id: ManagedSyncOperationId {
            namespace: "d".repeat(32),
            sequence: 1,
        },
        intent: ManagedSyncIntent {
            expected_account: context(1).account_id,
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
                    app_id: "org.example.browser".into(),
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
pub(super) fn row() -> Attachment {
    let set = centeralsync_core::SyncSet {
        id: "c".repeat(32),
        name: "Browser files".into(),
        local_root: "/owned/folder".into(),
        account_id: Some(context(1).account_id),
        group_ids: vec![],
        enabled: true,
        mode: SyncMode::SendReceive,
        resource_creation_pending: false,
        last_sync_ms: None,
        preserved_copies: vec![],
    };
    Attachment {
        id: "e".repeat(32),
        revision: 7,
        account_id: context(1).account_id,
        application_id: "org.example.browser".into(),
        application_name: "org.example.browser".into(),
        sync_point_id: set.id.clone(),
        local_root: set.local_root.clone(),
        mode: set.mode,
        enabled: true,
        stopped: false,
        needs_review: false,
        set: Some(set),
        last_result: None,
        last_completed_sync_ms: None,
    }
}
pub(super) fn finish(
    state: &mut State,
    ticket: Ticket,
    requests: Vec<ManagedSyncRequestRecord>,
    attachments: Vec<Attachment>,
) -> Option<Ticket> {
    let account_id = ticket.context.account_id.clone();
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Ok("Owned model completion".into()),
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            account_id,
            requests,
            attachments,
            pending_approvals: vec![],
        }),
    })
}
pub(super) fn loaded() -> State {
    let mut state = State::default();
    state.set_context(Some(context(1)));
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, ticket, vec![request()], vec![row()]).is_none());
    assert!(state.loaded());
    state
}
pub(super) fn populated() -> State {
    let mut state = loaded();
    let mut item = row();
    item.set.as_mut().unwrap().name = "Retained browser folder".into();
    item.set.as_mut().unwrap().preserved_copies = vec![
        "/owned/folder/extension-settings.sync-conflict-owned-device.json".into(),
        "/owned/folder/nested/browser-settings.sync-conflict-other-device.json".into(),
    ];
    let mut approved = request();
    approved.operation_id.sequence += 1;
    approved.revision = item.revision;
    approved.status = ManagedSyncStatus::Approved;
    approved.attachment_id = Some(item.id.clone());
    approved.selected_mode = Some(centeral_sdk::managed_sync::ManagedSyncMode::SendReceive);
    approved.intent.descriptor = ManagedFolderDescriptor::CenteralSyncV1 {
        set_id: item.sync_point_id.clone(),
        name: "Browser extension settings".into(),
    };
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, ticket, vec![request(), approved], vec![item]).is_none());
    state
}

pub(super) fn populated_for_render() -> State {
    let mut state = populated();
    let mut requests = state.requests().to_vec();
    let attachments = state.attachments().to_vec();
    requests[0].app_id = format!("org.example.centeral.native-folder.{}", "d".repeat(32));
    let app_id = requests[0].app_id.clone();
    for resource in &mut requests[0].intent.expected_bundle {
        resource.key.app_id = app_id.clone();
    }
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, ticket, requests, attachments).is_none());
    state
}

fn completed_report(request: &ManagedSyncRequestRecord) -> super::super::managed::LocalRunReport {
    use centeral::service::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    super::super::managed::LocalRunReport {
        request: request.clone(),
        captured_at: std::time::Instant::now(),
        status: Status::Current {
            run_id: 7,
            update_sequence: 2,
            receipt_age: std::time::Duration::from_secs(120),
            observation: Observation::LocalCompleted(Box::new(
                centeral_sdk::folder_run::FolderRunCompletion {
                    bundle: centeral_sdk::folder_run::FolderRunBundle::from_resources(
                        &request.app_id,
                        request.intent.descriptor.set_id(),
                        &request.intent.expected_bundle,
                    )
                    .unwrap(),
                    mode: request.selected_mode.unwrap(),
                    checkpoint: [7; 32],
                    logical_entries: 40,
                    uploaded: 12,
                    downloaded: 8,
                    deleted_local: 2,
                    deleted_remote: 1,
                    conflicts: 2,
                    preserved_local: 2,
                },
            )),
        },
    }
}

fn refresh_reports(
    state: &mut State,
    attachments: Vec<Attachment>,
    reports: Vec<super::super::managed::LocalRunReport>,
) {
    let requests = state.requests().to_vec();
    let ticket = state.admit(Action::Refresh).unwrap();
    let account_id = ticket.context.account_id.clone();
    assert!(
        state
            .finish(Completion {
                peer: None,
                ticket,
                operation: Ok("Owned status fixture".into()),
                snapshot: Ok(Snapshot {
                    account_id,
                    requests,
                    attachments,
                    pending_approvals: vec![],
                    local_reports: reports
                }),
            })
            .is_none()
    );
}

pub(super) fn local_report_for_render(case: &str) -> State {
    use centeral::service::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let mut state = populated_for_render();
    let mut item = state.attachments()[0].clone();
    item.last_result = Some("Legacy successful result should not repeat".into());
    item.last_completed_sync_ms = Some(1_700_000_000_000);
    let request = state
        .requests()
        .iter()
        .find(|r| r.attachment_id.as_deref() == Some(item.id.as_str()))
        .unwrap();
    let mut report = completed_report(request);
    match case {
        "completed" | "pending" => {}
        "running" => {
            if let Status::Current { observation, .. } = &mut report.status {
                *observation = Observation::Running;
            }
        }
        "unknown" => report.status = Status::Unknown,
        "ambiguous" => report.status = Status::Ambiguous,
        "recovery" => {
            item.needs_review = true;
            item.last_result = Some("A later sync needs attention".into());
        }
        _ => panic!("unknown local report fixture"),
    }
    refresh_reports(&mut state, vec![item.clone()], vec![report]);
    if case == "pending" {
        assert!(state.admit(Action::Sync(item)).is_some());
    }
    state
}

#[test]
fn local_reports_are_ephemeral_exact_bound_and_do_not_gate_actions() {
    use centeral::service::ManagedLocalRunObservation as Observation;
    use centeral::service::ManagedLocalRunStatus as Status;
    let mut state = local_report_for_render("completed");
    let item = state.attachments()[0].clone();
    let durable_before = serde_json::to_value(&item).unwrap();
    let report = state.local_report(&item).unwrap().clone();
    let mut ui = UiState::default();
    reconcile(&mut ui, &state);
    let semantic_before = semantic_revision(&ui);
    assert!(state.can_sync(&item) && state.can_change(&item));
    for variant in 0..5 {
        let mut invalid = report.clone();
        match variant {
            0 => invalid.request.revision += 1,
            1 => {
                invalid.request.selected_mode =
                    Some(centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly)
            }
            2 => invalid.request.intent.expected_bundle[0].public_key = "f".repeat(64),
            3 => {
                if let Status::Current {
                    observation: Observation::LocalCompleted(value),
                    ..
                } = &mut invalid.status
                {
                    let mut wrong_request = report.request.clone();
                    wrong_request.intent.expected_bundle[0].public_key = "f".repeat(64);
                    value.bundle = centeral_sdk::folder_run::FolderRunBundle::from_resources(
                        &wrong_request.app_id,
                        wrong_request.intent.descriptor.set_id(),
                        &wrong_request.intent.expected_bundle,
                    )
                    .unwrap();
                }
            }
            _ => {}
        }
        let reports = if variant == 4 {
            vec![report.clone(), report.clone()]
        } else {
            vec![invalid]
        };
        refresh_reports(&mut state, vec![item.clone()], reports);
        assert!(state.loaded() && state.local_report(&item).is_none());
        assert!(
            state.can_sync(&item) && state.can_change(&item),
            "observation does not become authorization"
        );
        assert_eq!(
            serde_json::to_value(&state.attachments()[0]).unwrap(),
            durable_before
        );
        reconcile(&mut ui, &state);
        assert_eq!(
            semantic_revision(&ui),
            semantic_before,
            "ephemeral reports must not change action identities"
        );
    }
    refresh_reports(&mut state, vec![item.clone()], vec![report.clone()]);
    assert!(state.local_report(&item).is_some());
    let ticket = state.admit(Action::Refresh).unwrap();
    state.set_context(Some(context(2)));
    assert!(
        state
            .finish(Completion {
                peer: None,
                ticket,
                operation: Ok("Late status".into()),
                snapshot: Ok(Snapshot {
                    account_id: context(1).account_id,
                    requests: vec![report.request.clone()],
                    attachments: vec![item.clone()],
                    pending_approvals: vec![],
                    local_reports: vec![report]
                }),
            })
            .is_none()
    );
    assert!(!state.loaded() && state.local_report(&item).is_none());
}

#[test]
fn local_report_copy_keeps_current_observation_separate_from_saved_history_and_errors() {
    let mut state = local_report_for_render("completed");
    let item = state.attachments()[0].clone();
    let result = local_run_presentation(&state, &item, false);
    assert_eq!(
        result.summary,
        "Completed · 12 uploads · 8 downloads · 2 local deletions · 1 shared deletion · 2 conflicts · 2 copies preserved"
    );
    assert!(!result.summary_is_error && result.retained_error.is_none());
    assert!(
        result
            .age
            .as_deref()
            .is_some_and(|value| value.starts_with("Reported "))
    );
    assert_eq!(
        local_report_age(std::time::Duration::from_secs(120)),
        "Reported 2 min ago"
    );
    // Defensive presentation only: the reducer rejects an actual NeedsReview
    // row's old report. Even a caller supplying error styling must not tint success.
    let result = local_run_presentation(&state, &item, true);
    assert!(!result.summary_is_error && result.retained_error == item.last_result);
    let mut empty = state.local_report(&item).unwrap().clone();
    if let centeral::service::ManagedLocalRunStatus::Current {
        observation: centeral::service::ManagedLocalRunObservation::LocalCompleted(value),
        ..
    } = &mut empty.status
    {
        value.uploaded = 0;
        value.downloaded = 0;
        value.deleted_local = 0;
        value.deleted_remote = 0;
        value.conflicts = 0;
        value.preserved_local = 0;
    }
    refresh_reports(&mut state, vec![item.clone()], vec![empty]);
    assert_eq!(
        local_run_presentation(&state, &item, false).summary,
        "Completed · no changes reported"
    );
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(
        state
            .finish(Completion {
                peer: None,
                ticket,
                operation: Ok("Data action completed".into()),
                snapshot: Err("Owned status refresh unavailable".into())
            })
            .is_none()
    );
    assert!(state.local_report(&item).is_none());
    assert!(state.error().unwrap().contains("status refresh"));
    for (case, summary, saved) in [
        ("running", "Reported running", false),
        ("unknown", "Run report unavailable", true),
        (
            "ambiguous",
            "Multiple folder owners · report unavailable",
            false,
        ),
        ("pending", "Sync requested; waiting for its result", false),
        ("recovery", "A later sync needs attention", true),
    ] {
        let state = local_report_for_render(case);
        let item = &state.attachments()[0];
        let copy = local_run_presentation(&state, item, item.needs_review);
        assert_eq!(copy.summary, summary);
        assert_eq!(copy.summary_is_error, case == "recovery");
        if case == "running" {
            assert!(
                copy.age
                    .as_deref()
                    .is_some_and(|age| age.starts_with("Reported "))
            );
        }
        assert_eq!(
            copy.age
                .as_ref()
                .is_some_and(|s| s.starts_with("Saved local completion ")),
            saved
        );
        if case == "recovery" {
            assert!(state.local_report(item).is_none());
        }
    }
}

pub(super) fn open(ui: &mut UiState, state: &State, request: ManagedSyncRequestRecord) -> u64 {
    let (focus, effect) = update(
        ui,
        state,
        Message::Review(state.context().unwrap().clone(), request),
    );
    assert!(effect.is_none());
    assert_eq!(focus.units(), 1);
    drop(focus); // Actual focus traversal is qualified only after the main widget is wired.
    ui.form.as_ref().unwrap().generation()
}
pub(super) fn choose(ui: &mut UiState, state: &State, generation: u64) -> PickerToken {
    let (task, effect) = update(ui, state, Message::ChooseFolder(generation));
    assert_eq!(task.units(), 0);
    let Some(Effect::ChooseFolder(token)) = effect else {
        panic!("current picker request")
    };
    assert!(!is_quiescent(ui));
    token
}
fn inert(ui: &mut UiState, state: &State, message: Message) {
    let (task, effect) = update(ui, state, message);
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
}
pub(super) fn selected_root() -> (tempfile::TempDir, RootSnapshot) {
    let directory = tempfile::tempdir().unwrap();
    let proof = centeralsync_core::RootProof::open_existing(directory.path()).unwrap();
    let snapshot = proof.snapshot().clone();
    (directory, snapshot)
}

#[test]
fn reopened_review_rejects_old_generation_and_changed_request_picker_result() {
    let mut state = loaded();
    let mut ui = UiState::default();
    let first = open(&mut ui, &state, request());
    let (focus, effect) = update(&mut ui, &state, Message::Cancel(first));
    assert_eq!(focus.units(), 1);
    assert!(effect.is_none());
    drop(focus);
    let current = open(&mut ui, &state, request());
    assert_ne!(first, current);
    inert(&mut ui, &state, Message::Cancel(first));
    inert(
        &mut ui,
        &state,
        Message::Direction(first, SyncMode::SendOnly),
    );
    inert(&mut ui, &state, Message::ChooseFolder(first));
    assert!(
        matches!(ui.form.as_ref(), Some(Form::Approval { token, mode: SyncMode::ReceiveOnly, .. }) if token.generation == current)
    );
    let token = choose(&mut ui, &state, current);
    let mut wrong = token.clone();
    wrong.request.revision += 1;
    inert(&mut ui, &state, Message::FolderChosen(wrong, Ok(None)));
    assert_eq!(ui.picker.as_ref(), Some(&token));
    let mut changed = request();
    changed.revision += 1;
    let refresh = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, refresh, vec![changed.clone()], vec![row()]).is_none());
    let (_directory, root) = selected_root();
    inert(
        &mut ui,
        &state,
        Message::FolderChosen(token, Ok(Some(root))),
    );
    assert!(is_quiescent(&ui));
    assert!(matches!(
        ui.form.as_ref(),
        Some(Form::Approval {
            root: None,
            choosing: false,
            error: Some(_),
            ..
        })
    ));
    inert(&mut ui, &state, Message::Approve(current));
    let (focus, effect) = update(&mut ui, &state, Message::Cancel(current));
    assert_eq!(focus.units(), 1);
    assert!(effect.is_none());
    drop(focus);
    inert(&mut ui, &state, Message::Review(context(1), request()));
    open(&mut ui, &state, changed);
    assert!(state.pending_approvals().is_empty() && state.pending().is_none());
}

#[test]
fn canceled_or_replaced_review_retains_picker_until_its_exact_completion() {
    let mut state = loaded();
    let mut ui = UiState::default();
    let generation = open(&mut ui, &state, request());
    let old = choose(&mut ui, &state, generation);
    let (focus, effect) = update(&mut ui, &state, Message::Cancel(generation));
    assert_eq!(focus.units(), 1);
    assert!(effect.is_none());
    drop(focus);
    assert!(!has_form(&ui, &state) && !is_quiescent(&ui));
    inert(&mut ui, &state, Message::Review(context(1), request()));
    inert(
        &mut ui,
        &state,
        Message::FolderChosen(old.clone(), Ok(None)),
    );
    assert!(is_quiescent(&ui) && !has_form(&ui, &state));
    let generation = open(&mut ui, &state, request());
    let active = choose(&mut ui, &state, generation);
    state.set_context(Some(context(2)));
    reconcile(&mut ui, &state);
    assert!(!has_form(&ui, &state) && !is_quiescent(&ui));
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, ticket, vec![request()], vec![row()]).is_none());
    inert(&mut ui, &state, Message::FolderChosen(old, Ok(None)));
    assert_eq!(ui.picker.as_ref(), Some(&active));
    let (_directory, root) = selected_root();
    inert(
        &mut ui,
        &state,
        Message::FolderChosen(active, Ok(Some(root))),
    );
    assert!(is_quiescent(&ui) && !has_form(&ui, &state));
    assert!(state.pending_approvals().is_empty() && state.pending().is_none());
}

#[test]
fn no_folder_selection_reports_neutral_feedback_and_preserves_previous_root() {
    for had_root in [false, true] {
        let state = loaded();
        let mut ui = UiState::default();
        let generation = open(&mut ui, &state, request());
        let (_directory, previous) = selected_root();
        if had_root {
            let token = choose(&mut ui, &state, generation);
            let (focus, effect) = update(
                &mut ui,
                &state,
                Message::FolderChosen(token, Ok(Some(previous.clone()))),
            );
            assert_eq!(focus.units(), 1);
            assert!(effect.is_none());
            inert(&mut ui, &state, Message::Relinquished(generation, true));
        }
        let token = choose(&mut ui, &state, generation);
        let (focus, effect) = update(&mut ui, &state, Message::FolderChosen(token, Ok(None)));
        assert_eq!(focus.units(), 1);
        assert!(effect.is_none(), "no selection must never approve a folder");
        assert!(is_quiescent(&ui) && ui.picker.is_none());
        let Some(Form::Approval {
            root,
            choosing,
            error,
            relinquished,
            ..
        }) = ui.form.as_ref()
        else {
            panic!("the current review stays open");
        };
        assert!(!choosing);
        assert_eq!(root.as_ref(), had_root.then_some(&previous));
        assert_eq!(
            *relinquished, had_root,
            "no selection must not invent or revoke a writer acknowledgement"
        );
        assert_eq!(
            error.as_deref(),
            Some(if had_root {
                "No new folder was selected. Your previous folder is unchanged."
            } else {
                "No folder was selected. Choose a folder to continue."
            })
        );
        assert!(state.pending().is_none() && state.pending_approvals().is_empty());
        if !had_root {
            inert(&mut ui, &state, Message::Approve(generation));
        }
    }
}

#[test]
fn chooser_failure_preserves_previous_root_and_ignores_late_completion() {
    const FAILURE: &str = "The desktop did not allow the folder chooser request. No folder was selected. You can cancel this review.";
    for had_root in [false, true] {
        let state = loaded();
        let mut ui = UiState::default();
        let generation = open(&mut ui, &state, request());
        let (_directory, previous) = selected_root();
        if had_root {
            let token = choose(&mut ui, &state, generation);
            let (_, effect) = update(
                &mut ui,
                &state,
                Message::FolderChosen(token, Ok(Some(previous.clone()))),
            );
            assert!(effect.is_none());
            inert(&mut ui, &state, Message::Relinquished(generation, true));
        }
        let token = choose(&mut ui, &state, generation);
        let mut wrong = token.clone();
        wrong.request.revision += 1;
        inert(
            &mut ui,
            &state,
            Message::FolderChosen(wrong, Err(FAILURE.into())),
        );
        assert_eq!(ui.picker.as_ref(), Some(&token));
        let (focus, effect) = update(
            &mut ui,
            &state,
            Message::FolderChosen(token, Err(FAILURE.into())),
        );
        assert_eq!(focus.units(), 1);
        assert!(
            effect.is_none(),
            "chooser failure must never approve or write a folder"
        );
        let Some(Form::Approval {
            root,
            choosing,
            error,
            relinquished,
            ..
        }) = ui.form.as_ref()
        else {
            panic!("the current review stays open");
        };
        assert!(!choosing && ui.picker.is_none());
        assert_eq!(root.as_ref(), had_root.then_some(&previous));
        assert_eq!(*relinquished, had_root);
        assert_eq!(error.as_deref(), Some(FAILURE));
        assert!(state.pending().is_none() && state.pending_approvals().is_empty());
        if !had_root {
            inert(&mut ui, &state, Message::Approve(generation));
        }

        let late = choose(&mut ui, &state, generation);
        let (_, effect) = update(&mut ui, &state, Message::Cancel(generation));
        assert!(effect.is_none());
        inert(
            &mut ui,
            &state,
            Message::FolderChosen(late, Err(FAILURE.into())),
        );
        assert!(is_quiescent(&ui) && !has_form(&ui, &state));
        assert!(state.pending().is_none() && state.pending_approvals().is_empty());
    }
}

#[test]
fn busy_picker_return_clears_choosing_and_new_root_resets_writer_acknowledgment() {
    let mut state = loaded();
    let mut ui = UiState::default();
    let generation = open(&mut ui, &state, request());
    let token = choose(&mut ui, &state, generation);
    let refresh = state.admit(Action::Refresh).unwrap();
    let (_directory, root) = selected_root();
    inert(
        &mut ui,
        &state,
        Message::FolderChosen(token, Ok(Some(root.clone()))),
    );
    assert!(is_quiescent(&ui));
    assert!(matches!(
        ui.form.as_ref(),
        Some(Form::Approval {
            root: None,
            choosing: false,
            error: Some(_),
            ..
        })
    ));
    assert_eq!(state.pending(), Some(&refresh));
    assert!(finish(&mut state, refresh, vec![request()], vec![row()]).is_none());
    inert(&mut ui, &state, Message::Relinquished(generation, true));
    let next = choose(&mut ui, &state, generation);
    let (focus, effect) = update(&mut ui, &state, Message::FolderChosen(next, Ok(Some(root))));
    assert_eq!(focus.units(), 1);
    assert!(effect.is_none());
    drop(focus);
    assert!(matches!(
        ui.form.as_ref(),
        Some(Form::Approval {
            root: Some(_),
            choosing: false,
            relinquished: false,
            error: None,
            ..
        })
    ));
    inert(&mut ui, &state, Message::Approve(generation));
    assert!(state.pending_approvals().is_empty() && state.pending().is_none());
}

#[test]
fn deferred_review_uses_current_row_and_achieved_intent_only_acknowledges() {
    for achieved in [false, true] {
        let mut state = loaded();
        let old = row();
        let work = state.admit(Action::Sync(old.clone())).unwrap();
        assert!(state.request_drain(Action::Pause(old.clone())));
        let mut changed = old.clone();
        changed.revision += 1;
        if achieved {
            changed.enabled = false;
            changed.set.as_mut().unwrap().enabled = false;
        }
        assert!(finish(&mut state, work, vec![request()], vec![changed.clone()]).is_none());
        assert!(state.deferred().is_some() && state.pending().is_none());
        let mut ui = UiState::default();
        inert(
            &mut ui,
            &state,
            Message::AskDeferred(context(1), Action::Pause(old)),
        );
        if achieved {
            inert(
                &mut ui,
                &state,
                Message::AskDeferred(context(1), Action::Pause(changed.clone())),
            );
            let (task, effect) = update(
                &mut ui,
                &state,
                Message::Run(context(1), Action::AcknowledgeDrain(changed.clone())),
            );
            assert_eq!(task.units(), 0);
            assert!(
                matches!(effect, Some(Effect::Run { context: c, action: Action::AcknowledgeDrain(ref current) }) if c == context(1) && current == &changed)
            );
            assert!(state.acknowledge_deferred(&changed));
            assert!(state.pending().is_none() && state.deferred().is_none());
            inert(
                &mut ui,
                &state,
                Message::Run(context(1), Action::AcknowledgeDrain(changed)),
            );
        } else {
            let (focus, effect) = update(
                &mut ui,
                &state,
                Message::AskDeferred(context(1), Action::Pause(changed.clone())),
            );
            assert_eq!(focus.units(), 1);
            assert!(effect.is_none());
            drop(focus);
            let generation = ui.form.as_ref().unwrap().generation();
            inert(&mut ui, &state, Message::ConfirmAction(generation - 1));
            let (task, effect) = update(&mut ui, &state, Message::ConfirmAction(generation));
            assert_eq!(task.units(), 0);
            let Some(Effect::ConfirmDeferred { context: c, action }) = effect else {
                panic!("explicit deferred review effect")
            };
            assert_eq!(c, context(1));
            assert_eq!(action, Action::Pause(changed.clone()));
            let ticket = state
                .confirm_deferred(action)
                .expect("current reviewed row admitted");
            assert_eq!(ticket.action, Action::Pause(changed));
            assert!(state.deferred().is_none());
            // Admission only: no executor or RPC is polled by this model test.
            inert(&mut ui, &state, Message::ConfirmAction(generation));
        }
    }
}

#[test]
fn attachment_title_uses_only_bound_approved_names_and_retained_fallbacks() {
    let state = populated();
    let item = state.attachments()[0].clone();
    assert_eq!(item.application_name, item.application_id);
    assert_eq!(attachment_name(&state, &item), "Browser extension settings");
    for change in 0..7 {
        let mut altered = populated();
        let mut requests = altered.requests().to_vec();
        match change {
            0 => requests[1].intent.expected_account = "f".repeat(64),
            1 => requests[1].app_id = "org.other.browser".into(),
            2 => requests[1].attachment_id = Some("f".repeat(32)),
            3 => requests[1].revision += 1,
            4 => requests[1].status = ManagedSyncStatus::NeedsReview,
            5 => {
                requests[1].selected_mode =
                    Some(centeral_sdk::managed_sync::ManagedSyncMode::SendOnly)
            }
            _ => {
                requests[1].intent.descriptor = ManagedFolderDescriptor::CenteralSyncV1 {
                    set_id: "f".repeat(32),
                    name: "Unapproved replacement".into(),
                }
            }
        }
        let ticket = altered.admit(Action::Refresh).unwrap();
        assert!(finish(&mut altered, ticket, requests, vec![item.clone()]).is_none());
        assert_eq!(attachment_name(&altered, &item), "Retained browser folder");
        assert_eq!(
            altered.attachments()[0],
            item,
            "presentation never rewrites executor identity"
        );
    }
    let mut uncertain = item.clone();
    uncertain.needs_review = true;
    assert_eq!(
        attachment_name(&state, &uncertain),
        "Retained browser folder"
    );
    let empty = State::default();
    let mut retained = item.clone();
    retained.set = None;
    retained.application_name = "Retained friendly name".into();
    assert_eq!(attachment_name(&empty, &retained), "Retained friendly name");
    retained.application_name = retained.application_id.clone();
    assert_eq!(attachment_name(&empty, &retained), "Application folder");
    retained.set = item.set.clone();
    retained.set.as_mut().unwrap().local_root = "/different-root".into();
    assert_eq!(attachment_name(&empty, &retained), "Application folder");
}

#[test]
fn recorded_copy_disclosure_is_read_only_and_rejects_replaced_rows() {
    let mut state = populated();
    let item = state.attachments()[0].clone();
    let mut ui = UiState::default();
    reconcile(&mut ui, &state);
    let toggle = Message::ToggleCopies(context(1), item.clone());
    let target = semantic_fixture_target(&ui, &state, &toggle).unwrap();
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    assert!(copies_expanded(&ui, &context(1), &item));
    assert_eq!(state.attachments(), std::slice::from_ref(&item));
    assert!(
        resolve_semantic(&ui, &state, target).is_none(),
        "a consumed semantic revision cannot toggle twice"
    );
    assert!(select_application(
        &mut ui,
        Some(item.application_id.clone())
    ));
    assert!(ui.expanded_copies.is_empty());
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    assert!(copies_expanded(&ui, &context(1), &item));
    let (task, effect) = update(&mut ui, &state, Message::AllApplications(Some(context(1))));
    assert_eq!(task.units(), 1);
    assert!(effect.is_none());
    drop(task);
    assert!(ui.expanded_copies.is_empty());
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    let busy = state.admit(Action::Sync(item.clone())).unwrap();
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    assert!(!copies_expanded(&ui, &context(1), &item));
    assert_eq!(
        state.pending().unwrap(),
        &busy,
        "reading copies does not retire the owned job"
    );
    let requests = state.requests().to_vec();
    assert!(finish(&mut state, busy, requests, vec![item.clone()]).is_none());
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    let stale = semantic_fixture_target(&ui, &state, &toggle).unwrap();
    let mut changed = item.clone();
    changed
        .set
        .as_mut()
        .unwrap()
        .preserved_copies
        .push("/owned/folder/new-recorded-copy".into());
    let ticket = state.admit(Action::Refresh).unwrap();
    let requests = state.requests().to_vec();
    assert!(finish(&mut state, ticket, requests, vec![changed.clone()]).is_none());
    reconcile(&mut ui, &state);
    assert!(ui.expanded_copies.is_empty());
    assert!(resolve_semantic(&ui, &state, stale).is_none());
    inert(&mut ui, &state, toggle);
    assert!(ui.expanded_copies.is_empty());
    let fresh = Message::ToggleCopies(context(1), changed.clone());
    let (task, effect) = update(&mut ui, &state, fresh.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    state.set_context(Some(context(2)));
    reconcile(&mut ui, &state);
    assert!(ui.expanded_copies.is_empty());
    inert(&mut ui, &state, fresh);
    assert!(
        state.attachments().is_empty(),
        "context retirement clears the presentation inventory"
    );
}

#[test]
fn technical_review_details_are_read_only_and_bound_to_the_current_form() {
    let mut state = loaded();
    let mut ui = UiState::default();
    let generation = open(&mut ui, &state, request());
    let original = ui.form.clone();
    let toggle = Message::ToggleTechnicalDetails(context(1), generation);
    let target = semantic_fixture_target(&ui, &state, &toggle).unwrap();
    let (task, effect) = update(&mut ui, &state, toggle.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    assert!(technical_expanded(&ui, &context(1), generation));
    assert_eq!(
        ui.form, original,
        "disclosure does not edit approval/root/direction"
    );
    assert!(resolve_semantic(&ui, &state, target).is_none());
    inert(&mut ui, &state, Message::Approve(generation));
    let (task, effect) = update(&mut ui, &state, Message::Cancel(generation));
    assert_eq!(task.units(), 1);
    assert!(effect.is_none());
    drop(task);
    assert!(ui.technical_details.is_none());
    let replacement = open(&mut ui, &state, request());
    assert_ne!(generation, replacement);
    inert(&mut ui, &state, toggle);
    assert!(!technical_expanded(&ui, &context(1), replacement));
    let fresh = Message::ToggleTechnicalDetails(context(1), replacement);
    let stale = semantic_fixture_target(&ui, &state, &fresh).unwrap();
    let (task, effect) = update(&mut ui, &state, fresh.clone());
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    state.set_context(Some(context(2)));
    reconcile(&mut ui, &state);
    assert!(ui.form.is_none() && ui.technical_details.is_none());
    assert!(resolve_semantic(&ui, &state, stale).is_none());
    inert(&mut ui, &state, fresh);
    assert!(state.pending().is_none());
}

#[test]
fn decline_and_saved_approval_keep_technical_details_inspectable_without_mutation() {
    let mut state = loaded();
    let (_directory, root) = selected_root();
    let pending = PendingApproval {
        store_id: "f".repeat(32).try_into().unwrap(),
        review: LocalReview {
            request: request(),
            root,
            mode: SyncMode::ReceiveOnly,
            caller_relinquished: true,
        },
    };
    for action in [
        Action::Decline(request()),
        Action::CancelApproval(pending.clone()),
    ] {
        if matches!(action, Action::CancelApproval(_)) {
            let ticket = state.admit(Action::Refresh).unwrap();
            assert!(
                state
                    .finish(Completion {
                        peer: None,
                        ticket,
                        operation: Ok("Owned model completion".into()),
                        snapshot: Ok(Snapshot {
                            local_reports: Vec::new(),
                            account_id: context(1).account_id,
                            requests: vec![request()],
                            attachments: vec![row()],
                            pending_approvals: vec![pending.clone()],
                        }),
                    })
                    .is_none()
            );
        }
        let mut ui = UiState::default();
        let (task, effect) = update(
            &mut ui,
            &state,
            Message::AskAction(context(1), action.clone()),
        );
        assert_eq!(task.units(), 1);
        assert!(effect.is_none());
        drop(task);
        let original = ui.form.clone();
        let generation = ui.form.as_ref().unwrap().generation();
        let toggle = Message::ToggleTechnicalDetails(context(1), generation);
        assert!(semantic_fixture_target(&ui, &state, &toggle).is_some());
        let (task, effect) = update(&mut ui, &state, toggle);
        assert_eq!(task.units(), 0);
        assert!(effect.is_none());
        assert!(technical_expanded(&ui, &context(1), generation));
        assert_eq!(ui.form, original);
        assert!(action_current(&state, &action));
        let (task, effect) = update(&mut ui, &state, Message::Cancel(generation));
        assert_eq!(task.units(), 1);
        assert!(effect.is_none());
        drop(task);
        assert!(ui.form.is_none() && ui.technical_details.is_none());
        assert!(state.pending().is_none());
    }
    assert_eq!(state.pending_approvals(), std::slice::from_ref(&pending));
}

#[test]
fn integration_labels_require_one_exact_nonblank_catalog_name() {
    let id = "org.example.browser";
    let app = AppRecord {
        id: id.into(),
        display_name: "Browser Companion".into(),
        protocols: vec![],
    };
    assert_eq!(integration_name(&[], id), id);
    assert_eq!(integration_identity(&[], id), id);
    let apps = vec![app.clone()];
    assert_eq!(integration_name(&apps, id), "Browser Companion");
    assert_eq!(
        integration_identity(&apps, id),
        "Browser Companion · org.example.browser"
    );
    let mut blank = app.clone();
    blank.display_name = "  \n ".into();
    assert_eq!(integration_name(&[blank], id), id);
    let mut other = app.clone();
    other.id = "org.example.browser.other".into();
    assert_eq!(integration_name(&[other], id), id);
    let mut duplicate = app.clone();
    duplicate.display_name = "Other name".into();
    assert_eq!(integration_name(&[app.clone(), duplicate], id), id);
    let mut same = app;
    same.display_name = id.into();
    assert_eq!(integration_identity(&[same], id), id);
}

fn access_group(
    request: &ManagedSyncRequestRecord,
    included: usize,
) -> centeral_sdk::protocol::GroupRecord {
    centeral_sdk::protocol::GroupRecord {
        id: "f".repeat(64),
        name: "Family".into(),
        created_at: 0,
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: request.intent.expected_account.clone(),
            role: centeral_sdk::protocol::GroupRole::Admin,
        }],
        resources: request
            .intent
            .expected_bundle
            .iter()
            .take(included)
            .map(|r| r.key.clone())
            .collect(),
    }
}

fn access_fixture(
    included: usize,
) -> (
    UiState,
    State,
    FolderAccessIntent,
    centeral_sdk::protocol::GroupRecord,
) {
    let state = populated();
    let item = state.attachments()[0].clone();
    let request = folder_access::request(&state, &item).unwrap().clone();
    let context = state.context().unwrap().clone();
    let group = access_group(&request, included);
    let mut ui = UiState::default();
    reconcile_access(
        &mut ui,
        &state,
        Some(FolderAccessSnapshot {
            context: &context,
            groups: std::slice::from_ref(&group),
            resources: &request.intent.expected_bundle,
            error: None,
        }),
    );
    let (task, effect) = update(
        &mut ui,
        &state,
        Message::ToggleAccess(context.clone(), item.clone()),
    );
    assert_eq!(task.units(), 0);
    assert!(effect.is_none());
    let intent = FolderAccessIntent {
        context,
        expected_attachment: item,
        expected_request: request,
        group_id: group.id.clone(),
        revoke: included > 0,
    };
    (ui, state, intent, group)
}

#[test]
fn folder_access_review_emits_only_exact_intent_and_preserves_sync_ownership() {
    for count in [0, 1, 3] {
        let (mut ui, state, intent, group) = access_fixture(count);
        let before = state.attachments().to_vec();
        let requests = state.requests().to_vec();
        assert_eq!(
            folder_access::included(&group, &intent.expected_request),
            count
        );
        assert!(access_intent_current(&ui, &state, &intent));
        let mut inverse = intent.clone();
        inverse.revoke = !inverse.revoke;
        assert_eq!(access_intent_current(&ui, &state, &inverse), count == 1);
        assert_ne!(
            folder_access_control_id(&intent),
            folder_access_control_id(&inverse)
        );
        if count == 1 {
            let (task, effect) = update(
                &mut ui,
                &state,
                Message::ReviewAccess(Box::new(inverse.clone())),
            );
            assert_eq!(task.units(), 0);
            assert!(matches!(effect, Some(Effect::ReviewAccess(actual)) if *actual == inverse));
        }
        let message = Message::ReviewAccess(Box::new(intent.clone()));
        let native = semantic_adapter::target(&ui, &state, &message).unwrap();
        assert!(matches!(
            resolve_semantic(&ui, &state, native),
            Some(Message::ReviewAccess(_))
        ));
        let (task, effect) = update(&mut ui, &state, message);
        assert_eq!(task.units(), 0);
        assert!(matches!(effect, Some(Effect::ReviewAccess(actual)) if *actual == intent));
        assert!(state.is_quiescent());
        assert_eq!(before, state.attachments());
        assert_eq!(requests, state.requests());
        assert!(ui.form.is_none());
    }
}

#[test]
fn folder_access_unknown_changed_bundle_and_group_role_revoke_stale_native_action() {
    let (mut ui, state, intent, mut group) = access_fixture(3);
    let message = Message::ReviewAccess(Box::new(intent.clone()));
    let native = semantic_adapter::target(&ui, &state, &message).unwrap();
    reconcile_access(&mut ui, &state, None);
    assert!(!access_intent_current(&ui, &state, &intent));
    assert!(resolve_semantic(&ui, &state, native).is_none());
    assert!(update(&mut ui, &state, message).1.is_none());
    let mut resources = intent.expected_request.intent.expected_bundle.clone();
    resources[0].public_key = "9".repeat(64);
    reconcile_access(
        &mut ui,
        &state,
        Some(FolderAccessSnapshot {
            context: &intent.context,
            groups: std::slice::from_ref(&group),
            resources: &resources,
            error: None,
        }),
    );
    assert!(!access_intent_current(&ui, &state, &intent));
    group.members[0].role = centeral_sdk::protocol::GroupRole::Spectator;
    reconcile_access(
        &mut ui,
        &state,
        Some(FolderAccessSnapshot {
            context: &intent.context,
            groups: std::slice::from_ref(&group),
            resources: &intent.expected_request.intent.expected_bundle,
            error: None,
        }),
    );
    assert_eq!(folder_access::included(&group, &intent.expected_request), 3);
    assert!(!access_intent_current(&ui, &state, &intent));
    group.members[0].role = centeral_sdk::protocol::GroupRole::Admin;
    reconcile_access(
        &mut ui,
        &state,
        Some(FolderAccessSnapshot {
            context: &intent.context,
            groups: std::slice::from_ref(&group),
            resources: &intent.expected_request.intent.expected_bundle,
            error: Some("Access refresh failed"),
        }),
    );
    assert!(!access_intent_current(&ui, &state, &intent));
}

#[test]
fn folder_access_replaced_request_context_and_closed_disclosure_cannot_dispatch() {
    let (mut ui, mut state, intent, _) = access_fixture(0);
    let message = Message::ReviewAccess(Box::new(intent.clone()));
    let native = semantic_adapter::target(&ui, &state, &message).unwrap();
    let _ = update(
        &mut ui,
        &state,
        Message::ToggleAccess(intent.context.clone(), intent.expected_attachment.clone()),
    );
    assert!(
        access_intent_current(&ui, &state, &intent),
        "main confirmation validation is independent of disclosure expansion"
    );
    assert!(update(&mut ui, &state, message.clone()).1.is_none());
    assert!(resolve_semantic(&ui, &state, native).is_none());
    let mut requests = state.requests().to_vec();
    let items = state.attachments().to_vec();
    requests
        .iter_mut()
        .find(|r| r.attachment_id.is_some())
        .unwrap()
        .revision += 1;
    let ticket = state.admit(Action::Refresh).unwrap();
    assert!(finish(&mut state, ticket, requests, items).is_none());
    reconcile(&mut ui, &state);
    assert!(!access_intent_current(&ui, &state, &intent));
    state.set_context(Some(context(2)));
    reconcile(&mut ui, &state);
    assert!(ui.folder_access.is_none());
    assert!(ui.expanded_access.is_empty());
    assert!(update(&mut ui, &state, message).1.is_none());
}

pub(super) fn peer_report_for_render(case: &str) -> State {
    use super::super::managed::{PeerCandidate, PeerResult};
    use centeral::service::{PeerManagedRunReport, PeerManagedRunStatus, PeerManagedRunTarget};
    let mut state = local_report_for_render("completed");
    let row = state.attachments()[0].clone();
    assert!(state.peer_control(&PeerAction::Toggle(Box::new(row.clone()))));
    let inventory = state.peer_inventory(&row).unwrap();
    let ticket = state.admit(Action::Peer(inventory)).unwrap();
    let target = PeerManagedRunTarget {
        account_public_key: row.account_id.clone(),
        device_id: "f".repeat(64),
        generation: 9,
    };
    let finish_peer = |state: &mut State, ticket: Ticket, peer| {
        state.finish(Completion {
            ticket,
            peer: Some(peer),
            operation: Ok("Owned report fixture".into()),
            snapshot: Err("Observation does not replace local data".into()),
        });
    };
    finish_peer(
        &mut state,
        ticket,
        PeerResult::Inventory(vec![PeerCandidate {
            target: target.clone(),
            label: "Work laptop".into(),
            needs_identity: case == "details",
        }]),
    );
    if case == "not-checked" {
        return state;
    }
    if case == "details" {
        let peer = state.peer_view(&row).unwrap();
        let details = PeerAction::Details {
            binding: Box::new(peer.binding.clone()),
            generation: peer.generation,
        };
        assert!(state.peer_control(&details));
    }
    let peer = state.peer_view(&row).unwrap();
    let select = PeerAction::Select {
        binding: Box::new(peer.binding.clone()),
        generation: peer.generation,
        target: target.clone(),
    };
    assert!(state.peer_control(&select));
    let action = state.peer_check(&row).unwrap();
    let ticket = state.admit(Action::Peer(action)).unwrap();
    if case == "checking" {
        return state;
    }
    let peer = state.peer_view(&row).unwrap();
    let now = std::time::Instant::now();
    let result = match case {
        "unsupported" => PeerResult::Unsupported,
        "unavailable" => PeerResult::Unavailable,
        "completed" | "details" | "singular" | "compare-match" | "compare-differ"
        | "compare-running" => {
            let [
                uploaded,
                downloaded,
                deleted_local,
                deleted_remote,
                conflicts,
                preserved_local,
            ] = if case == "singular" {
                [1; 6]
            } else {
                [12, 8, 2, 1, 2, 2]
            };
            let view = centeral_sdk::folder_run::CompletedFolderView {
                bundle: peer.binding.bundle.clone(),
                schema: 1,
                mode: centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly,
                checkpoint: [7; 32],
                logical_entries: 4,
            };
            let mut report = PeerManagedRunReport {
                account_public_key: target.account_public_key,
                device_id: target.device_id,
                generation: target.generation,
                bundle: peer.binding.bundle.clone(),
                status: PeerManagedRunStatus::ReportedCompleted {
                    age_at_peer_snapshot: std::time::Duration::from_secs(7200),
                    query_elapsed: std::time::Duration::from_millis(85),
                    uploaded,
                    downloaded,
                    deleted_local,
                    deleted_remote,
                    conflicts,
                    preserved_local,
                },
                query_started: now - std::time::Duration::from_millis(85),
                received: now,
                completed_view: None,
                action_counts: None,
                unavailable_reason: None,
            };
            if case.starts_with("compare-") {
                let mut local_view = view.clone();
                local_view.mode = centeral_sdk::managed_sync::ManagedSyncMode::SendOnly;
                if case == "compare-differ" {
                    local_view.checkpoint[0] ^= 1;
                }
                report.completed_view = Some(view);
                if case == "compare-running" {
                    report.status = PeerManagedRunStatus::ReportedRunning {
                        age_at_peer_snapshot: std::time::Duration::from_secs(2),
                        query_elapsed: std::time::Duration::from_millis(85),
                    };
                    report.completed_view = None;
                }
                PeerResult::CompletedReport {
                    report: Box::new(report),
                    local: Some(super::super::managed::CompletedPair {
                        local: centeral_sdk::folder_run::LocalCompletedFolderView {
                            view: local_view,
                            age: std::time::Duration::from_secs(60),
                        },
                        captured_at: now,
                    }),
                }
            } else {
                PeerResult::CompletedReport {
                    report: Box::new(report),
                    local: None,
                }
            }
        }
        _ => panic!("unknown peer fixture"),
    };
    finish_peer(&mut state, ticket, result);
    state
}

#[test]
fn device_reports_keep_historical_ages_actions_and_semantic_target_identity() {
    let mut state = peer_report_for_render("completed");
    let item = state.attachments()[0].clone();
    let context = state.context().unwrap().clone();
    let sync_id = launcher(&context, &Action::Sync(item.clone()));
    let stop_id = launcher(&context, &Action::Stop(item.clone()));
    let (summary, ages) = peer_report_summary(&state, &item);
    assert_eq!(
        summary,
        "Reported completed · 12 uploads · 8 downloads · 2 local deletions · 1 shared deletion · 2 conflicts · 2 copies preserved"
    );
    let singular = peer_report_for_render("singular");
    assert_eq!(
        peer_report_summary(&singular, &singular.attachments()[0]).0,
        "Reported completed · 1 upload · 1 download · 1 local deletion · 1 shared deletion · 1 conflict · 1 copy preserved"
    );
    assert!(summary.starts_with("Reported completed ·") && !summary.contains("Up to date"));
    assert!(
        ages.iter()
            .any(|age| age == "Run was 2 hr old when reported")
    );
    assert!(ages.iter().any(|age| age.starts_with("Last checked ")));
    assert!(!ages.iter().any(|age| age.starts_with("Query to reply:")));
    let details = peer_report_for_render("details");
    assert!(
        peer_report_summary(&details, &details.attachments()[0])
            .1
            .iter()
            .any(|age| age == "Query to reply: less than 1 sec")
    );
    let mut ui = UiState::default();
    reconcile(&mut ui, &state);
    let check = Message::Run(
        context.clone(),
        Action::Peer(state.peer_check(&item).unwrap()),
    );
    let target = semantic_adapter::target(&ui, &state, &check).unwrap();
    let (_, effect) = update(&mut ui, &state, check.clone());
    assert!(matches!(
        effect,
        Some(Effect::Run {
            action: Action::Peer(PeerAction::Check { .. }),
            ..
        })
    ));
    assert!(state.peer_control(&PeerAction::Toggle(Box::new(item.clone()))));
    assert!(state.peer_control(&PeerAction::Toggle(Box::new(item.clone()))));
    reconcile(&mut ui, &state);
    assert!(resolve_semantic(&ui, &state, target).is_none());
    assert!(update(&mut ui, &state, check).1.is_none());
    assert_eq!(launcher(&context, &Action::Sync(item.clone())), sync_id);
    assert_eq!(launcher(&context, &Action::Stop(item.clone())), stop_id);
    assert!(
        action_current(&state, &Action::Sync(item.clone()))
            && action_current(&state, &Action::Stop(item))
    );
    for (case, expected) in [
        ("compare-match", "Last completed syncs match"),
        ("compare-differ", "Last completed syncs differ"),
        ("compare-running", "Comparison unavailable"),
    ] {
        let mut compared = peer_report_for_render(case);
        let row = compared.attachments()[0].clone();
        let shown = completed_view_presentation(&compared, &row);
        assert_eq!(shown.headline, expected);
        if case != "compare-running" {
            assert!(
                shown
                    .details
                    .iter()
                    .any(|line| line.starts_with("This device: Send only"))
            );
            assert!(
                shown
                    .details
                    .iter()
                    .any(|line| line.starts_with("Other device: Receive only"))
            );
        }
        let action = Action::Sync(row.clone());
        assert!(compared.admit(action).is_some());
        assert_eq!(
            completed_view_presentation(&compared, &row).headline,
            "Comparison unavailable",
            "a new admitted local run cannot resurrect an older comparison"
        );
    }
    let mut retired = peer_report_for_render("compare-match");
    let context = retired.context().unwrap().clone();
    let row = retired.attachments()[0].clone();
    let received = match &retired.peer_view(&row).unwrap().outcome {
        PeerOutcome::Report(report) => report.received,
        _ => unreachable!(),
    };
    assert!(!retired.observe_completed_connections(
        &context,
        &[],
        received - std::time::Duration::from_secs(1)
    ));
    assert_eq!(
        completed_view_presentation(&retired, &row).headline,
        "Last completed syncs match"
    );
    assert!(retired.observe_completed_connections(
        &context,
        &[],
        received + std::time::Duration::from_secs(1)
    ));
    assert_eq!(
        completed_view_presentation(&retired, &row).headline,
        "Comparison unavailable"
    );
    for case in ["not-checked", "checking", "unsupported", "unavailable"] {
        let state = peer_report_for_render(case);
        let row = &state.attachments()[0];
        let (summary, _) = peer_report_summary(&state, row);
        assert!(!summary.contains("completed") && !summary.contains("Up to date"));
        assert!(
            action_current(&state, &Action::Sync(row.clone()))
                && action_current(&state, &Action::Stop(row.clone()))
        );
    }
}
