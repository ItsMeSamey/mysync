//! Admission and retained-evidence tests. No Provider, portal or network is started.
use super::*;

impl Controller {
    pub(crate) fn prepare_owned_inspection_ledger(
        journal: &Path,
        scope: FolderPolicyScope,
        selected: &Path,
        locator: String,
    ) -> std::result::Result<ui::ShareKey, String> {
        let saved = HostUploadJournal {
            profile: upload::UploadProfile::LegacyV1,
            alternate_profile: None,
            scope,
            local_path: selected.to_owned(),
            policy: None,
            policy_revision: None,
            recovery_locator: Some(locator),
            recovery_anchor: None,
            local_retirement: None,
            consumed: Vec::new(),
            retired: false,
        };
        saved.validate(&saved.scope.account)?;
        staging_name(&saved).map_err(|_| "Owned inspection locator invalid")?;
        let mut ledger = Ledger::open(journal, &saved.scope.account)?;
        if ledger.state.host_upload.is_some() {
            return Err("Owned inspection journal already exists".into());
        }
        let key = saved.key();
        ledger.state.host_upload = Some(saved);
        ledger.save()?;
        Ok(key)
    }
}

fn saved() -> HostUploadJournal {
    HostUploadJournal {
        profile: upload::UploadProfile::LegacyV1,
        alternate_profile: None,
        scope: FolderPolicyScope {
            target: FolderPolicyTarget {
                provider_instance: "saved-provider".into(),
                export_id: "saved-export".into(),
                export_revision: 3,
            },
            account: "a".repeat(64),
            device: "b".repeat(64),
            resource: centeral_sdk::protocol::ResourceKey {
                app_id: APP.into(),
                resource_id: "saved-folder".into(),
            },
            public_key: "c".repeat(64),
            root_binding: "d".repeat(64),
        },
        local_path: PathBuf::from("/owned/saved-folder"),
        policy: None,
        policy_revision: None,
        recovery_anchor: None,
        local_retirement: None,
        recovery_locator: Some(format!(".centeral-folder-upload-{}", "a".repeat(32))),
        consumed: Vec::new(),
        retired: false,
    }
}

fn overview(saved: &HostUploadJournal) -> ui::Projection {
    ui::Projection {
        scope: ui::Scope {
            controller: OpaqueId::new(),
            account_id: saved.scope.account.clone(),
            generation: 7,
        },
        revision: 11,
        catalog: ui::CatalogState::Ready,
        own: vec![saved.recovery_row()],
        available: Vec::new(),
        addition_recovery: Vec::new(),
        pending_notifications: 0,
        choose_available: false,
        refresh_available: true,
        screen: ui::Screen::Overview,
    }
}

#[test]
fn cold_inspection_requires_exact_saved_row_and_current_controller() {
    let saved = saved();
    saved.validate(&saved.scope.account).unwrap();
    let key = saved.key();
    let initial = overview(&saved);
    assert!(admissible(&initial, &key));
    assert_eq!(
        staging_name(&saved).unwrap(),
        saved.recovery_locator.clone().unwrap()
    );
    for invalid in [
        None,
        Some("../.centeral-folder-upload-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Some(".centeral-folder-upload-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        Some(".centeral-folder-upload-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Some(".centeral-folder-upload-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/child"),
    ] {
        let mut malformed = saved.clone();
        malformed.recovery_locator = invalid.map(str::to_owned);
        assert!(staging_name(&malformed).is_err());
    }
    let mut changed_key = key.clone();
    changed_key.revision += 1;
    assert!(!admissible(&initial, &changed_key));
    let mut changed = initial.clone();
    changed.own.push(saved.recovery_row());
    assert!(
        !admissible(&changed, &key),
        "ambiguous saved rows cannot select an owner"
    );
    changed = initial.clone();
    changed.refresh_available = false;
    assert!(!admissible(&changed, &key));
    changed = initial.clone();
    changed.own[0].stop_available = true;
    assert!(
        !admissible(&changed, &key),
        "a live owner must use its original lifecycle"
    );
    changed = initial.clone();
    changed.own[0]
        .upload_cleanup
        .as_mut()
        .unwrap()
        .retained_recovery = false;
    assert!(!admissible(&changed, &key));
    changed = initial.clone();
    changed.own[0]
        .upload_cleanup
        .as_mut()
        .unwrap()
        .recovery_locator = None;
    assert!(!admissible(&changed, &key));

    for stale_scope in [false, true] {
        let (owner, mut commands) = super::super::tests::controller(initial.clone());
        let mut intent = ui::Intent {
            scope: initial.scope.clone(),
            projection_revision: initial.revision,
            operation: ui::Operation::InspectRecovery(key.clone()),
        };
        if stale_scope {
            intent.scope.generation += 1;
        } else {
            intent.projection_revision -= 1;
        }
        assert_eq!(owner.dispatch(intent), Err(ui::Issue::Changed));
        assert!(
            commands.try_recv().is_err(),
            "stale inspection reached the actor"
        );
    }
    let (owner, mut commands) = super::super::tests::controller(initial.clone());
    let operation = ui::Operation::InspectRecovery(key.clone());
    owner
        .dispatch(ui::Intent {
            scope: initial.scope,
            projection_revision: initial.revision,
            operation: operation.clone(),
        })
        .unwrap();
    assert_eq!(commands.try_recv().unwrap().operation, operation);
    assert!(
        !admissible(&owner.snapshot(), &key),
        "one admitted inspection cannot be duplicated"
    );
    assert!(!super::super::admissible(
        &owner.snapshot(),
        &ui::Operation::ChooseFolder
    ));

    let review = OpaqueId::new();
    let mut confirmation = overview(&saved);
    confirmation.screen = ui::Screen::Review(ui::Review {
        id: review,
        key: key.clone(),
        name: "Saved recovery".into(),
        local_path: "/owned/selected".into(),
        recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
        purpose: ui::ReviewPurpose::InspectRecovery {
            report: Some(ui::RecoveryInspection {
                saved_operations: 0,
                unresolved_operations: 0,
                empty_cleanup: Some(ui::EmptyRecoveryState::Eligible),
            }),
        },
        access: None,
        additions: None,
        phase: ui::ExportPhase::Ready,
        start_available: false,
        cancel_available: true,
    });
    let remove = ui::Operation::RetireEmptyRecovery {
        review,
        share: key.clone(),
    };
    assert!(super::super::admissible(&confirmation, &remove));
    assert!(!retirement_admissible(&confirmation, OpaqueId::new(), &key));
    assert!(!super::super::admissible(
        &confirmation,
        &ui::Operation::Start {
            review,
            share: key.clone()
        }
    ));
    for state in [
        None,
        Some(ui::EmptyRecoveryState::Retiring),
        Some(ui::EmptyRecoveryState::Completed),
    ] {
        let mut other = confirmation.clone();
        let ui::Screen::Review(shown) = &mut other.screen else {
            unreachable!()
        };
        let ui::ReviewPurpose::InspectRecovery {
            report: Some(report),
        } = &mut shown.purpose
        else {
            unreachable!()
        };
        report.empty_cleanup = state;
        assert!(
            !super::super::admissible(&other, &remove),
            "only the explicit eligible confirmation admits removal"
        );
    }
    let (owner, mut commands) = super::super::tests::controller(confirmation.clone());
    owner
        .dispatch(ui::Intent {
            scope: confirmation.scope,
            projection_revision: confirmation.revision,
            operation: remove.clone(),
        })
        .unwrap();
    assert_eq!(commands.try_recv().unwrap().operation, remove);
    assert!(
        !super::super::admissible(&owner.snapshot(), &remove),
        "one pending confirmation cannot be replayed"
    );
    assert!(
        super::super::admissible(
            &owner.snapshot(),
            &ui::Operation::CancelReview { review, share: key }
        ),
        "ordinary Close remains available while the actual original owner finishes"
    );
    owner.fail(ui::Issue::Changed);
    assert!(
        matches!(&owner.snapshot().screen, ui::Screen::Review(shown)
        if matches!(shown.purpose, ui::ReviewPurpose::InspectRecovery { report: None })),
        "generic context failure must invalidate a previous read report, not use qualification fallback"
    );
}

#[test]
fn inspection_cancel_keeps_saved_debt_and_rejects_start_or_replacement() {
    let temporary = tempfile::tempdir().unwrap();
    let journal = temporary.path().join("requester");
    let saved = saved();
    let key = saved.key();
    assert_eq!(
        Controller::prepare_owned_inspection_ledger(
            &journal,
            saved.scope.clone(),
            &saved.local_path,
            saved.recovery_locator.clone().unwrap()
        )
        .unwrap(),
        key
    );
    let ledger = Ledger::open(&journal, &saved.scope.account).unwrap();
    let before = std::fs::read(journal.join("operations.json")).unwrap();
    assert!(
        Ledger::open(&journal, &saved.scope.account).is_err(),
        "the concrete ledger owner must retain the original single lock"
    );
    let encoded: serde_json::Value = serde_json::from_slice(&before).unwrap();
    assert!(
        encoded["host_upload"].get("recovery_anchor").is_none()
            && encoded["host_upload"].get("local_retirement").is_none(),
        "legacy inspection must not manufacture new-format recovery authority"
    );
    let mut initial = overview(&saved);
    let review = OpaqueId::new();
    initial.screen = ui::Screen::Review(ui::Review {
        id: review,
        key: key.clone(),
        name: "Saved recovery".into(),
        local_path: String::new(),
        recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
        purpose: ui::ReviewPurpose::InspectRecovery {
            report: Some(ui::RecoveryInspection {
                saved_operations: 1,
                unresolved_operations: 1,
                empty_cleanup: None,
            }),
        },
        access: None,
        additions: None,
        phase: ui::ExportPhase::Ready,
        start_available: false,
        cancel_available: true,
    });
    assert!(!admissible(&initial, &key));
    assert!(!super::super::admissible(
        &initial,
        &ui::Operation::Start {
            review,
            share: key.clone(),
        }
    ));
    assert!(!super::super::admissible(
        &initial,
        &ui::Operation::CancelReview {
            review: OpaqueId::new(),
            share: key.clone(),
        }
    ));
    let mut replacement = key.clone();
    replacement.revision += 1;
    assert!(!super::super::admissible(
        &initial,
        &ui::Operation::CancelReview {
            review,
            share: replacement,
        }
    ));
    let (owner, mut commands) = super::super::tests::controller(initial.clone());
    let cancel = ui::Operation::CancelReview {
        review,
        share: key.clone(),
    };
    owner
        .dispatch(ui::Intent {
            scope: initial.scope,
            projection_revision: initial.revision,
            operation: cancel.clone(),
        })
        .unwrap();
    assert_eq!(commands.try_recv().unwrap().operation, cancel);
    let acknowledged = owner.cancelled_review.lock().unwrap().clone().unwrap();
    assert_eq!(acknowledged.review, review);
    assert_eq!(acknowledged.share, key);
    let closing = owner.snapshot();
    assert!(matches!(&closing.screen, ui::Screen::Review(shown)
        if shown.phase == ui::ExportPhase::Stopping && !shown.start_available && !shown.cancel_available));
    assert!(!super::super::admissible(&closing, &cancel));
    assert_eq!(owner.owned_picker_trace().effect_starts, [0; 4]);
    assert_eq!(
        std::fs::read(journal.join("operations.json")).unwrap(),
        before
    );
    drop(ledger);
    let reopened = Ledger::open(&journal, &saved.scope.account).unwrap();
    assert!(reopened.upload_pending());
    assert!(reopened.state.host_upload.as_ref() == Some(&saved));
    let row = reopened.state.host_upload.as_ref().unwrap().recovery_row();
    assert!(row.cleanup_pending && !row.stop_available && !row.manage_access_available);
    assert!(
        !row.io_joined && !row.provider_outputs_settled,
        "admitting a new inspection Cancel cannot settle the historical owner"
    );
}

#[tokio::test]
async fn closing_waits_for_original_inspection_chooser_without_retiring_saved_debt() {
    use std::{future::Future, task::Poll};
    let temporary = tempfile::tempdir().unwrap();
    let journal = temporary.path().join("requester");
    let saved = saved();
    let mut ledger = Ledger::open(&journal, &saved.scope.account).unwrap();
    ledger.state.host_upload = Some(saved.clone());
    ledger.save().unwrap();
    let before = std::fs::read(journal.join("operations.json")).unwrap();
    let key = saved.key();
    let review = OpaqueId::new();
    let mut initial = overview(&saved);
    initial.screen = ui::Screen::Review(ui::Review {
        id: review,
        key: key.clone(),
        name: "Saved recovery".into(),
        local_path: String::new(),
        recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
        purpose: ui::ReviewPurpose::InspectRecovery { report: None },
        access: None,
        additions: None,
        phase: ui::ExportPhase::Opening,
        start_available: false,
        cancel_available: true,
    });
    let (cancelled, mut cancelled_commands) = super::super::tests::controller(initial.clone());
    let (unused_selection, unused_response) = tokio::sync::oneshot::channel();
    *cancelled.pending_inspection_selection.lock().unwrap() = Some(unused_response);
    cancelled
        .dispatch(ui::Intent {
            scope: initial.scope.clone(),
            projection_revision: initial.revision,
            operation: ui::Operation::CancelReview {
                review,
                share: key.clone(),
            },
        })
        .unwrap();
    assert!(cancelled_commands.try_recv().is_ok());
    assert_eq!(
        cancelled.select_inspection_path(review, &key).await,
        Err(ui::Issue::Cancelled)
    );
    assert!(
        cancelled
            .pending_inspection_selection
            .lock()
            .unwrap()
            .is_some()
            && !cancelled.stops.lock().unwrap().inspection_picker,
        "already-admitted Cancel must reject before opening or consuming the chooser"
    );
    assert!(unused_selection.send(None).is_ok());
    drop(cancelled);

    let (owner, _commands) = super::super::tests::controller(initial);
    let (release, response) = tokio::sync::oneshot::channel();
    *owner.pending_inspection_selection.lock().unwrap() = Some(response);
    let (entered, entering) = tokio::sync::oneshot::channel();
    let (selected, selection_result) = tokio::sync::oneshot::channel();
    let original = tokio::spawn({
        let owner = owner.clone();
        let journal = journal.clone();
        async move {
            let selecting = owner.select_inspection_path(review, &key);
            tokio::pin!(selecting);
            let early = std::future::poll_fn(|cx| {
                Poll::Ready(match selecting.as_mut().poll(cx) {
                    Poll::Ready(result) => Some(result),
                    Poll::Pending => None,
                })
            })
            .await;
            let _ = entered.send(early.is_none());
            let result = match early {
                Some(result) => result,
                None => selecting.await,
            };
            let _ = selected.send(result);
            // This actual task owns only the awaited chooser. No Provider/root
            // or historical upload owner is constructed by this fixture.
            Closure {
                tasks_joined: true,
                local_io_joined: true,
                sessions_settled: true,
                cleanup_pending: true,
                retained_recovery: Some(journal),
                ..Closure::default()
            }
        }
    });
    let original_id = original.id();
    *owner
        .actor
        .get()
        .expect("initialized test actor slot")
        .lock()
        .await = Some(original);
    let entered_pending = entering.await.unwrap();
    owner.request_stop();
    let pending = owner.join().await;
    let still_owned = owner
        .actor
        .get()
        .expect("initialized test actor slot")
        .lock()
        .await
        .as_ref()
        .map(|task| task.id())
        == Some(original_id);
    let chooser_still_pending = owner.stops.lock().unwrap().inspection_picker;
    // Release and join before assertions, including if the first observation failed.
    let released = release.send(None).is_ok();
    let joined = owner.join().await;
    let selected = selection_result.await.unwrap();
    assert!(entered_pending && released && still_owned && chooser_still_pending);
    assert!(pending.actor_running && !pending.tasks_joined && !pending.can_release_current_owner());
    assert!(pending.errors.iter().any(|error| error ==
        "Recovery inspection is waiting for the system folder chooser. Cancel the chooser to continue closing Centeral."));
    assert_eq!(selected, Ok(None));
    assert!(!owner.stops.lock().unwrap().inspection_picker);
    assert!(
        owner
            .actor
            .get()
            .expect("initialized test actor slot")
            .lock()
            .await
            .is_none()
            && joined.tasks_joined
            && !joined.actor_running
    );
    assert!(
        joined.can_release_current_owner() && !joined.fully_closed(),
        "joining the new chooser task must keep the saved recovery obligation distinct"
    );
    assert_eq!(owner.owned_picker_trace().effect_starts, [0; 4]);
    assert_eq!(
        std::fs::read(journal.join("operations.json")).unwrap(),
        before
    );
    drop(ledger);
    let reopened = Ledger::open(&journal, &saved.scope.account).unwrap();
    assert!(reopened.upload_pending() && reopened.state.host_upload.as_ref() == Some(&saved));
}
