use super::*;

fn context(account: &str, generation: u64) -> Context {
    Context {
        account_id: account.into(),
        generation,
        endpoint: centeral_sdk::Endpoint {
            port: 32123,
            token: "a".repeat(64),
        },
        config_dir: "/owned/provider".into(),
    }
}
fn row(account: &str) -> Attachment {
    let set = SyncSet {
        id: "b".repeat(32),
        name: "Browser data".into(),
        local_root: "/owned/folder".into(),
        account_id: Some(account.into()),
        group_ids: vec![],
        enabled: true,
        mode: SyncMode::SendReceive,
        resource_creation_pending: false,
        last_sync_ms: None,
        preserved_copies: vec![],
    };
    Attachment {
        id: "c".repeat(32),
        revision: 7,
        account_id: account.into(),
        application_id: "org.example.browser".into(),
        application_name: "Browser".into(),
        sync_point_id: "settings-folder".into(),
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
fn loaded() -> (State, Attachment) {
    let mut state = State::default();
    state.set_context(Some(context("account-a", 1)));
    let ticket = state.admit(Action::Refresh).unwrap();
    let row = row("account-a");
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Ok("Loaded".into()),
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            requests: vec![],
            pending_approvals: vec![],
            account_id: row.account_id.clone(),
            attachments: vec![row.clone()],
        }),
    });
    (state, row)
}
fn completion(ticket: Ticket, row: Attachment) -> Completion {
    Completion {
        peer: None,
        ticket,
        operation: Ok("Synced".into()),
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            requests: vec![],
            pending_approvals: vec![],
            account_id: row.account_id.clone(),
            attachments: vec![row],
        }),
    }
}

#[test]
fn account_replacement_drains_exact_old_job_without_accepting_old_rows() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    state.set_context(Some(context("account-b", 2)));
    assert!(!state.is_quiescent());
    assert!(state.admit(Action::Refresh).is_none());
    let mut stale = ticket.clone();
    stale.serial += 1;
    state.finish(completion(stale, row.clone()));
    assert!(!state.is_quiescent());
    state.finish(completion(ticket, row));
    assert!(state.is_quiescent());
    assert!(!state.loaded());
    assert!(state.attachments().is_empty());
    assert_eq!(
        state.admit(Action::Refresh).unwrap().context.account_id,
        "account-b"
    );
}

#[test]
fn paused_job_drains_before_pause_and_does_not_admit_another_sync() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    assert!(state.request_drain(Action::Pause(row.clone())));
    assert!(!state.request_drain(Action::Pause(row.clone())));
    assert!(state.admit(Action::Sync(row.clone())).is_none());
    let mut progressed = row.clone();
    progressed.set.as_mut().unwrap().last_sync_ms = Some(42);
    progressed.last_result = Some("Synced".into());
    let pause = state
        .finish(completion(ticket, progressed.clone()))
        .unwrap();
    assert!(matches!(pause.action, Action::Pause(ref expected) if expected == &progressed));
    assert!(!state.is_quiescent());
    progressed.enabled = false;
    progressed.revision += 1;
    state.finish(completion(pause, progressed.clone()));
    assert!(state.is_quiescent());
    assert!(!state.can_sync(&progressed));
}

#[test]
fn changed_configuration_never_rebases_a_queued_pause() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    assert!(state.request_drain(Action::Pause(row.clone())));
    let mut changed = row;
    changed.revision += 1;
    assert!(state.finish(completion(ticket, changed.clone())).is_none());
    assert!(state.is_quiescent());
    assert!(state.deferred().is_some());
    assert!(!state.can_sync(&changed));
    assert!(state.error().unwrap().contains("could not be verified"));
}

#[test]
fn ordinary_retirement_preserves_unknown_job_error() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    state.set_context(None);
    assert!(!state.is_quiescent());
    let mut done = completion(ticket, row);
    done.operation = Err("Provider response was lost; outcome unknown".into());
    state.finish(done);
    assert!(state.is_quiescent());
    assert!(state.shutdown_error().unwrap().contains("outcome unknown"));
    assert!(state.attachments().is_empty());
}

#[test]
fn refresh_failure_retains_rows_but_disables_mutation_and_auto_retry() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Err("Sync outcome unknown".into()),
        snapshot: Err("Registry unreadable".into()),
    });
    assert_eq!(state.attachments(), std::slice::from_ref(&row));
    assert!(!state.loaded());
    assert!(!state.can_sync(&row));
    assert!(!state.can_change(&row));
    assert!(state.error().unwrap().contains("Sync outcome unknown"));
    assert!(state.error().unwrap().contains("Registry unreadable"));
}

#[test]
fn duplicate_or_foreign_registry_rows_cannot_enable_actions() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Refresh).unwrap();
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Ok("Loaded".into()),
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            requests: vec![],
            pending_approvals: vec![],
            account_id: row.account_id.clone(),
            attachments: vec![row.clone(), row.clone()],
        }),
    });
    assert!(!state.loaded());
    assert!(!state.can_change(&row));
    let ticket = state.admit(Action::Refresh).unwrap();
    let mut foreign = row.clone();
    foreign.account_id = "account-b".into();
    state.finish(completion(ticket, foreign));
    assert!(!state.loaded());
    assert!(!state.can_change(&row));
}

#[test]
fn deferred_stop_preserves_unknown_sync_and_refresh_failures() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    assert!(state.request_drain(Action::Stop(row)));
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Err("Sync outcome unknown".into()),
        snapshot: Err("Registry unreadable".into()),
    });
    let error = state.error().unwrap();
    assert!(error.contains("Sync outcome unknown"));
    assert!(error.contains("Registry unreadable"));
    assert!(error.contains("pending pause or stop"));
    assert!(state.is_quiescent());
    assert!(state.deferred().is_some());
    assert!(state.admit(Action::Refresh).is_some());
}

#[test]
fn malformed_refresh_does_not_erase_the_operation_failure() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    state.finish(Completion {
        peer: None,
        ticket,
        operation: Err("Sync outcome unknown".into()),
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            requests: vec![],
            pending_approvals: vec![],
            account_id: row.account_id.clone(),
            attachments: vec![row.clone(), row.clone()],
        }),
    });
    assert!(state.error().unwrap().contains("Sync outcome unknown"));
    assert!(state.error().unwrap().contains("identity changed"));
    assert!(!state.can_auto_sync(&row));
}

#[test]
fn removal_hold_waits_for_actual_completion_before_stop_app_admission() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    assert!(state.hold_application(&row.application_id));
    assert!(!state.can_remove_application(&row.application_id));
    assert!(
        state
            .admit(Action::StopApplication(row.application_id.clone()))
            .is_none()
    );
    state.finish(completion(ticket, row.clone()));
    assert!(!state.can_auto_sync(&row));
    assert!(
        state
            .admit(Action::StopApplication(row.application_id))
            .is_some()
    );
}

#[test]
fn already_paused_deferred_intent_can_be_acknowledged_without_new_operation() {
    let (mut state, row) = loaded();
    let ticket = state.admit(Action::Sync(row.clone())).unwrap();
    assert!(state.request_drain(Action::Pause(row.clone())));
    let mut paused = row;
    paused.enabled = false;
    paused.revision += 1;
    state.finish(completion(ticket, paused.clone()));
    assert!(state.deferred().is_some());
    assert!(state.can_acknowledge_deferred(&paused));
    let mut wrong = paused.clone();
    wrong.account_id = "account-b".into();
    assert!(!state.acknowledge_deferred(&wrong));
    assert!(state.acknowledge_deferred(&paused));
    assert!(state.is_quiescent());
    assert!(state.deferred().is_none());
    assert!(!state.can_sync(&paused));
}

#[test]
fn approved_setup_can_continue_after_publication_before_first_sync() {
    let (mut state, mut row) = loaded();
    let ticket = state.admit(Action::Refresh).unwrap();
    row.set = None;
    row.needs_review = true;
    let same_id = row.id.clone();
    state.finish(completion(ticket, row.clone()));
    assert!(!state.can_auto_sync(&row));
    assert!(state.can_finish_setup(&row));
    let ticket = state.admit(Action::FinishSetup(row)).unwrap();
    assert!(matches!(ticket.action, Action::FinishSetup(ref saved) if saved.id == same_id));
}

// Pure presentation/reducer fixtures: no Provider, network, or filesystem work.
fn peer_completion(ticket: Ticket, result: PeerResult) -> Completion {
    Completion {
        peer: Some(result),
        ticket,
        operation: Err("Observation must not replace the data-operation outcome".into()),
        snapshot: Err("Observation must not replace the registry snapshot".into()),
    }
}

fn peer_request(row: &Attachment) -> ManagedSyncRequestRecord {
    use centeral_sdk::managed_sync::{ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncMode};
    use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};
    let set_id = row.sync_point_id.clone();
    ManagedSyncRequestRecord {
        app_id: row.application_id.clone(),
        operation_id: ManagedSyncOperationId {
            namespace: "d".repeat(32),
            sequence: 1,
        },
        intent: ManagedSyncIntent {
            expected_account: row.account_id.clone(),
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
                    app_id: row.application_id.clone(),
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
        revision: row.revision,
        status: ManagedSyncStatus::Approved,
        attachment_id: Some(row.id.clone()),
        selected_mode: Some(ManagedSyncMode::SendReceive),
    }
}

fn checking_peer() -> (State, Attachment, Ticket, PeerCandidate) {
    let mut state = State::default();
    let mut row = row(&"a".repeat(64));
    row.sync_point_id = row.set.as_ref().unwrap().id.clone();
    state.set_context(Some(context(&row.account_id, 1)));
    let ticket = state.admit(Action::Refresh).unwrap();
    let mut refreshed = completion(ticket, row.clone());
    refreshed.snapshot.as_mut().unwrap().requests.push(peer_request(&row));
    state.finish(refreshed);
    assert!(state.peer_control(&PeerAction::Toggle(Box::new(row.clone()))));
    let inventory = state
        .admit(Action::Peer(state.peer_inventory(&row).unwrap()))
        .unwrap();
    let first = PeerCandidate {
        target: centeral::service::PeerManagedRunTarget {
            account_public_key: "d".repeat(64),
            device_id: "e".repeat(64),
            generation: 7,
        },
        label: "Owned device".into(),
        needs_identity: false,
    };
    let mut second = first.clone();
    second.target.device_id = "f".repeat(64);
    second.target.generation += 1;
    second.label = "Another owned device".into();
    state.finish(peer_completion(
        inventory,
        PeerResult::Inventory(vec![first.clone(), second.clone()]),
    ));
    let peer = state.peer_view(&row).unwrap();
    assert!(state.peer_control(&PeerAction::Select {
        binding: Box::new(peer.binding.clone()),
        generation: peer.generation,
        target: first.target,
    }));
    let ticket = state
        .admit(Action::Peer(state.peer_check(&row).unwrap()))
        .unwrap();
    (state, row, ticket, second)
}

#[test]
fn peer_overview_preserves_observation_times_but_not_replaced_generations() {
    use centeral::service::{PeerManagedRunReport, PeerManagedRunStatus};
    let (mut state, row, ticket, second) = checking_peer();
    let at = std::time::Instant::now();
    let first = state.peer_view(&row).unwrap().candidates[0].clone();
    let bundle = state.peer_view(&row).unwrap().binding.bundle.clone();
    let report =
        |target: &centeral::service::PeerManagedRunTarget, status| PeerResult::CompletedReport {
            report: Box::new(PeerManagedRunReport {
                account_public_key: target.account_public_key.clone(),
                device_id: target.device_id.clone(),
                generation: target.generation,
                bundle: bundle.clone(),
                status,
                completed_view: None,
                action_counts: None,
                unavailable_reason: None,
                query_started: at,
                received: at,
            }),
            local: None,
        };
    let age = std::time::Duration::from_secs(1);
    state.finish(peer_completion(
        ticket,
        report(
            &first.target,
            PeerManagedRunStatus::ReportedRunning {
                age_at_peer_snapshot: age,
                query_elapsed: age,
            },
        ),
    ));
    let peer = state.peer_view(&row).unwrap();
    assert!(state.peer_control(&PeerAction::Select {
        binding: Box::new(peer.binding.clone()),
        generation: peer.generation,
        target: second.target.clone()
    }));
    let ticket = state
        .admit(Action::Peer(state.peer_check(&row).unwrap()))
        .unwrap();
    state.finish(peer_completion(
        ticket,
        report(
            &second.target,
            PeerManagedRunStatus::ReportedCompleted {
                age_at_peer_snapshot: age,
                query_elapsed: age,
                uploaded: 0,
                downloaded: 0,
                deleted_local: 0,
                deleted_remote: 0,
                conflicts: 2,
                preserved_local: 1,
            },
        ),
    ));
    let samples = &state.peer_view(&row).unwrap().overview;
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().any(|sample| sample.target == first.target
        && sample.run == PeerObservedRun::Running
        && sample.received == at));
    assert!(samples.iter().any(|sample| sample.target == second.target
        && sample.run
            == PeerObservedRun::Completed {
                conflicts: 2,
                preserved_local: 1,
            }
        && sample.received == at));
    let inventory = state
        .admit(Action::Peer(state.peer_inventory(&row).unwrap()))
        .unwrap();
    let mut replacement = first;
    replacement.target.generation += 1;
    state.finish(peer_completion(
        inventory,
        PeerResult::Inventory(vec![replacement, second.clone()]),
    ));
    let samples = &state.peer_view(&row).unwrap().overview;
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].target, second.target);
    assert_eq!(samples[0].received, at);
    state.set_context(None);
    assert!(state.peer_view(&row).is_none());
}

#[test]
fn peer_observation_keeps_data_admission_and_completion_independent() {
    for kind in 0..3 {
        for report_first in [false, true] {
            let (mut state, row, peer_ticket, _) = checking_peer();
            assert!(state.data_is_quiescent() && !state.is_quiescent());
            assert!(state.can_sync(&row) && state.can_change(&row));
            let action = match kind {
                0 => Action::Sync(row.clone()),
                1 => Action::Pause(row.clone()),
                _ => Action::Stop(row.clone()),
            };
            let data_ticket = state
                .admit(action)
                .expect("peer query must not gate a data action");
            assert_eq!(state.peer_pending(), Some(&peer_ticket));
            let requests = state.requests().to_vec();
            let mut changed = row.clone();
            changed.last_result = Some("Owned reducer data-operation result".into());
            if kind == 1 {
                changed.enabled = false;
                changed.revision += 1;
            }
            if kind == 2 {
                changed.stopped = true;
                changed.enabled = false;
                changed.revision += 1;
            }
            let data = Completion {
                peer: None,
                ticket: data_ticket.clone(),
                operation: Ok("Data operation finished".into()),
                snapshot: Ok(Snapshot {
                    account_id: row.account_id.clone(),
                    attachments: vec![changed.clone()],
                    requests,
                    pending_approvals: vec![],
                    local_reports: vec![],
                }),
            };
            if report_first {
                state.finish(peer_completion(
                    peer_ticket.clone(),
                    PeerResult::Unsupported,
                ));
                assert_eq!(state.pending(), Some(&data_ticket));
                assert_eq!(state.attachments(), std::slice::from_ref(&row));
                assert!(
                    state.local_report(&row).is_some(),
                    "peer completion must not clear the local report"
                );
                assert!(state.error().is_none());
            }
            state.finish(data);
            assert_eq!(state.attachments(), std::slice::from_ref(&changed));
            assert!(state.data_is_quiescent());
            if !report_first {
                assert!(
                    !state.is_quiescent(),
                    "data completion cannot join a peer observation"
                );
                state.finish(peer_completion(peer_ticket, PeerResult::Unsupported));
                assert_eq!(state.attachments(), std::slice::from_ref(&changed));
                assert!(
                    state.peer_view(&changed).is_none(),
                    "old attachment result cannot repopulate the changed row"
                );
            }
            assert!(state.is_quiescent());
            assert!(state.error().is_none() && state.shutdown_error().is_none());
        }
    }
}

#[test]
fn peer_replacement_preserves_exact_barrier_and_rejects_late_outcomes() {
    for change in 0..4 {
        let (mut state, row, ticket, second) = checking_peer();
        match change {
            0 => state.hide_peer(),
            1 => {
                let peer = state.peer_view(&row).unwrap();
                assert!(state.peer_control(&PeerAction::Select {
                    binding: Box::new(peer.binding.clone()),
                    generation: peer.generation,
                    target: second.target.clone(),
                }));
            }
            2 => {
                let mut replacement = state.context().unwrap().clone();
                replacement.generation += 1;
                state.set_context(Some(replacement));
            }
            _ => {
                let refresh = state.admit(Action::Refresh).unwrap();
                let mut requests = state.requests().to_vec();
                requests
                    .iter_mut()
                    .find(|request| request.attachment_id.as_deref() == Some(row.id.as_str()))
                    .unwrap()
                    .operation_id
                    .sequence += 1;
                state.finish(Completion {
                    peer: None,
                    ticket: refresh,
                    operation: Ok("New request observed".into()),
                    snapshot: Ok(Snapshot {
                        account_id: row.account_id.clone(),
                        attachments: vec![row.clone()],
                        requests,
                        pending_approvals: vec![],
                        local_reports: vec![],
                    }),
                });
            }
        }
        assert!(state.data_is_quiescent() && !state.is_quiescent());
        assert_eq!(state.peer_pending(), Some(&ticket));
        let mut stale = ticket.clone();
        stale.serial += 1;
        state.finish(peer_completion(stale, PeerResult::Unsupported));
        assert_eq!(state.peer_pending(), Some(&ticket));
        state.finish(peer_completion(ticket, PeerResult::Unsupported));
        assert!(state.is_quiescent() && state.shutdown_error().is_none());
        if change == 1 {
            let peer = state.peer_view(&row).unwrap();
            assert_eq!(peer.selected.as_ref(), Some(&second.target));
            assert!(matches!(peer.outcome, PeerOutcome::NotChecked));
        } else {
            assert!(state.peer_view(&row).is_none());
        }
    }
}
