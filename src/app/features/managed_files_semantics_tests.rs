//! Native-action admission tests using the actual managed reducer and its owned fixtures.
//! No executor, Provider RPC, native picker, or product filesystem mutation runs.
use super::super::tests as fixture;
use super::*;

fn current_target(ui: &UiState, state: &State, message: Message) -> SemanticTarget {
    let target = target(ui, state, &message).expect("visible current action");
    assert!(resolve(ui, state, target.clone()).is_some());
    target
}

fn reduce(ui: &mut UiState, state: &State, message: Message) -> Option<Effect> {
    let (task, effect) = update(ui, state, message);
    drop(task); // Never execute focus/picker work in these adapter tests.
    effect
}

#[test]
fn current_refresh_review_and_confirm_use_the_real_reducer_path() {
    let state = fixture::loaded();
    let mut ui = UiState::default();
    synchronize(&mut ui, &state);
    let refresh = current_target(
        &ui,
        &state,
        Message::Run(fixture::context(1), Action::Refresh),
    );
    assert!(matches!(
        resolve(&ui, &state, refresh),
        Some(Message::Run(_, Action::Refresh))
    ));
    let review = current_target(
        &ui,
        &state,
        Message::Review(fixture::context(1), fixture::request()),
    );
    assert!(
        matches!(resolve(&ui, &state, review), Some(Message::Review(_, request)) if request == fixture::request())
    );

    let pause = current_target(
        &ui,
        &state,
        Message::AskAction(fixture::context(1), Action::Pause(fixture::row())),
    );
    let message = resolve(&ui, &state, pause).unwrap();
    assert!(reduce(&mut ui, &state, message).is_none());
    synchronize(&mut ui, &state);
    let generation = ui.form.as_ref().unwrap().generation();
    let confirm = current_target(&ui, &state, Message::ConfirmAction(generation));
    let message = resolve(&ui, &state, confirm).unwrap();
    assert!(
        matches!(reduce(&mut ui, &state, message), Some(Effect::Run { context, action: Action::Pause(row) }) if context == fixture::context(1) && row == fixture::row())
    );
    assert!(ui.form.is_none());
}

#[test]
fn queued_action_rejects_account_or_provider_generation_replacement() {
    for replace_account in [false, true] {
        let mut state = fixture::loaded();
        let mut ui = UiState::default();
        synchronize(&mut ui, &state);
        let old = current_target(
            &ui,
            &state,
            Message::Run(fixture::context(1), Action::Refresh),
        );
        let mut replacement = fixture::context(if replace_account { 1 } else { 2 });
        if replace_account {
            replacement.account_id = "f".repeat(64);
        }
        state.set_context(Some(replacement.clone()));
        // Resolution independently checks live state, even before a UI synchronization.
        assert!(resolve(&ui, &state, old.clone()).is_none());
        synchronize(&mut ui, &state);
        assert!(resolve(&ui, &state, old).is_none());
        assert!(target(&ui, &state, &Message::Run(replacement, Action::Refresh)).is_some());
    }
}

#[test]
fn snapshot_changes_revoke_exact_row_and_request_targets() {
    for change in 0..3 {
        let mut state = fixture::loaded();
        let mut ui = UiState::default();
        synchronize(&mut ui, &state);
        let pause = current_target(
            &ui,
            &state,
            Message::AskAction(fixture::context(1), Action::Pause(fixture::row())),
        );
        let review = current_target(
            &ui,
            &state,
            Message::Review(fixture::context(1), fixture::request()),
        );
        let mut row = fixture::row();
        let mut request = fixture::request();
        match change {
            0 => row.revision += 1,
            // Same visible identity/revision is not authority to act on replaced content.
            1 => {
                row.local_root = "/owned/replacement".into();
                row.set.as_mut().unwrap().local_root = row.local_root.clone();
            }
            _ => request.revision += 1,
        }
        let refresh = state.admit(Action::Refresh).unwrap();
        assert!(
            fixture::finish(
                &mut state,
                refresh,
                vec![request.clone()],
                vec![row.clone()]
            )
            .is_none()
        );
        assert!(resolve(&ui, &state, pause.clone()).is_none());
        assert!(resolve(&ui, &state, review.clone()).is_none());
        synchronize(&mut ui, &state);
        assert!(resolve(&ui, &state, pause).is_none());
        assert!(resolve(&ui, &state, review).is_none());
        current_target(
            &ui,
            &state,
            Message::AskAction(fixture::context(1), Action::Pause(row)),
        );
        current_target(&ui, &state, Message::Review(fixture::context(1), request));
    }
}

#[test]
fn filter_and_visible_form_changes_revoke_actions_including_return_to_same_filter() {
    let state = fixture::loaded();
    let mut ui = UiState::default();
    synchronize(&mut ui, &state);
    let old = current_target(
        &ui,
        &state,
        Message::Review(fixture::context(1), fixture::request()),
    );
    assert!(select_application(
        &mut ui,
        Some("org.example.other".into())
    ));
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, old.clone()).is_none());
    assert!(
        target(
            &ui,
            &state,
            &Message::Review(fixture::context(1), fixture::request())
        )
        .is_none()
    );
    current_target(
        &ui,
        &state,
        Message::AllApplications(Some(fixture::context(1))),
    );
    assert!(select_application(&mut ui, None));
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, old).is_none());
    let refresh = current_target(
        &ui,
        &state,
        Message::Run(fixture::context(1), Action::Refresh),
    );
    let generation = fixture::open(&mut ui, &state, fixture::request());
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, refresh).is_none());
    assert!(
        target(
            &ui,
            &state,
            &Message::Run(fixture::context(1), Action::Refresh)
        )
        .is_none()
    );
    let cancel = current_target(&ui, &state, Message::Cancel(generation));
    let message = resolve(&ui, &state, cancel.clone()).unwrap();
    assert!(reduce(&mut ui, &state, message).is_none());
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, cancel).is_none());
}

#[test]
fn approval_target_is_revoked_by_direction_root_and_relinquished_changes() {
    let state = fixture::loaded();
    let mut ui = UiState::default();
    let generation = fixture::open(&mut ui, &state, fixture::request());
    synchronize(&mut ui, &state);
    assert!(target(&ui, &state, &Message::Approve(generation)).is_none());
    let first_picker = fixture::choose(&mut ui, &state, generation);
    let (_first_dir, first_root) = fixture::selected_root();
    assert!(
        reduce(
            &mut ui,
            &state,
            Message::FolderChosen(first_picker, Ok(Some(first_root)))
        )
        .is_none()
    );
    assert!(reduce(&mut ui, &state, Message::Relinquished(generation, true)).is_none());
    synchronize(&mut ui, &state);
    let before_direction = current_target(&ui, &state, Message::Approve(generation));
    assert!(
        reduce(
            &mut ui,
            &state,
            Message::Direction(generation, SyncMode::SendOnly)
        )
        .is_none()
    );
    assert!(resolve(&ui, &state, before_direction.clone()).is_none());
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, before_direction).is_none());
    let before_consent = current_target(&ui, &state, Message::Approve(generation));
    assert!(reduce(&mut ui, &state, Message::Relinquished(generation, false)).is_none());
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, before_consent).is_none());
    assert!(target(&ui, &state, &Message::Approve(generation)).is_none());
    assert!(reduce(&mut ui, &state, Message::Relinquished(generation, true)).is_none());
    synchronize(&mut ui, &state);
    let before_root = current_target(&ui, &state, Message::Approve(generation));
    let picker = fixture::choose(&mut ui, &state, generation);
    let (_second_dir, second_root) = fixture::selected_root();
    assert!(
        reduce(
            &mut ui,
            &state,
            Message::FolderChosen(picker, Ok(Some(second_root)))
        )
        .is_none()
    );
    synchronize(&mut ui, &state);
    assert!(resolve(&ui, &state, before_root).is_none());
    // Choosing another directory requires new explicit relinquishment.
    assert!(target(&ui, &state, &Message::Approve(generation)).is_none());
    assert!(reduce(&mut ui, &state, Message::Relinquished(generation, true)).is_none());
    synchronize(&mut ui, &state);
    let ready = current_target(&ui, &state, Message::Approve(generation));
    let message = resolve(&ui, &state, ready).unwrap();
    assert!(
        matches!(reduce(&mut ui, &state, message), Some(Effect::Run { action: Action::Approve(review), .. }) if review.mode == SyncMode::SendOnly && review.caller_relinquished)
    );
}

#[test]
fn native_targets_cannot_forge_picker_completion_or_bypass_approval_form() {
    let state = fixture::loaded();
    let mut ui = UiState::default();
    synchronize(&mut ui, &state);
    let (_directory, root) = fixture::selected_root();
    let review = LocalReview {
        request: fixture::request(),
        root: root.clone(),
        mode: SyncMode::ReceiveOnly,
        caller_relinquished: true,
    };
    for message in [
        Message::Run(fixture::context(1), Action::Approve(review.clone())),
        Message::AskAction(fixture::context(1), Action::Approve(review)),
        Message::Approve(1),
    ] {
        assert!(target(&ui, &state, &message).is_none());
    }
    let generation = fixture::open(&mut ui, &state, fixture::request());
    let picker = fixture::choose(&mut ui, &state, generation);
    synchronize(&mut ui, &state);
    assert!(
        target(
            &ui,
            &state,
            &Message::FolderChosen(picker.clone(), Ok(Some(root.clone())))
        )
        .is_none()
    );
    assert!(target(&ui, &state, &Message::Approve(generation)).is_none());
    assert!(
        reduce(
            &mut ui,
            &state,
            Message::FolderChosen(picker.clone(), Ok(Some(root)))
        )
        .is_none()
    );
    synchronize(&mut ui, &state);
    assert!(target(&ui, &state, &Message::FolderChosen(picker, Ok(None))).is_none());
}

#[test]
fn ambiguous_logical_identity_snapshot_revokes_actions_and_open_confirmation() {
    // The real State refuses ambiguity before exposing its records. This checks
    // that ingestion plus native-action invalidation; it does not fabricate a
    // loaded State that violates the registry's duplicate-identity invariant.
    for duplicate_request in [true, false] {
        let mut state = fixture::loaded();
        let mut ui = UiState::default();
        synchronize(&mut ui, &state);
        let queued_review = current_target(
            &ui,
            &state,
            Message::Review(fixture::context(1), fixture::request()),
        );
        let queued_pause = current_target(
            &ui,
            &state,
            Message::AskAction(fixture::context(1), Action::Pause(fixture::row())),
        );
        let action = if duplicate_request {
            Action::Decline(fixture::request())
        } else {
            Action::Pause(fixture::row())
        };
        assert!(
            reduce(
                &mut ui,
                &state,
                Message::AskAction(fixture::context(1), action)
            )
            .is_none()
        );
        synchronize(&mut ui, &state);
        let generation = ui.form.as_ref().unwrap().generation();
        let queued_confirm = current_target(&ui, &state, Message::ConfirmAction(generation));
        let mut requests = vec![fixture::request()];
        let mut rows = vec![fixture::row()];
        if duplicate_request {
            let mut duplicate = fixture::request();
            duplicate.revision += 1;
            duplicate.intent.suggested_name = "Different request payload".into();
            assert_eq!(duplicate.operation_id, requests[0].operation_id);
            assert_eq!(duplicate.app_id, requests[0].app_id);
            requests.push(duplicate);
        } else {
            let mut duplicate = fixture::row();
            duplicate.revision += 1;
            duplicate.local_root = "/owned/ambiguous-folder".into();
            duplicate.set.as_mut().unwrap().local_root = duplicate.local_root.clone();
            assert_eq!(duplicate.id, rows[0].id);
            rows.push(duplicate);
        }
        let ticket = state.admit(Action::Refresh).unwrap();
        assert!(fixture::finish(&mut state, ticket, requests, rows).is_none());
        assert!(!state.loaded());
        assert!(state.error().is_some());
        assert!(resolve(&ui, &state, queued_confirm.clone()).is_none());
        synchronize(&mut ui, &state);
        assert!(resolve(&ui, &state, queued_review).is_none());
        assert!(resolve(&ui, &state, queued_pause).is_none());
        assert!(resolve(&ui, &state, queued_confirm).is_none());
        assert!(target(&ui, &state, &Message::ConfirmAction(generation)).is_none());
        // Cancel remains reachable so the user can leave the stale confirmation
        // and request recovery instead of getting trapped in a disabled form.
        let cancel = current_target(&ui, &state, Message::Cancel(generation));
        let message = resolve(&ui, &state, cancel).unwrap();
        assert!(reduce(&mut ui, &state, message).is_none());
        synchronize(&mut ui, &state);
        assert!(
            target(
                &ui,
                &state,
                &Message::Review(fixture::context(1), fixture::request())
            )
            .is_none()
        );
        assert!(
            target(
                &ui,
                &state,
                &Message::AskAction(fixture::context(1), Action::Pause(fixture::row()))
            )
            .is_none()
        );
        current_target(
            &ui,
            &state,
            Message::Run(fixture::context(1), Action::Refresh),
        );
    }
}

#[test]
fn disabled_picker_controls_keep_radio_and_checkbox_presentation_state() {
    let state = fixture::loaded();
    let mut ui = UiState::default();
    let generation = fixture::open(&mut ui, &state, fixture::request());
    assert!(
        reduce(
            &mut ui,
            &state,
            Message::Direction(generation, SyncMode::SendOnly)
        )
        .is_none()
    );
    assert!(reduce(&mut ui, &state, Message::Relinquished(generation, true)).is_none());
    let picker = fixture::choose(&mut ui, &state, generation);
    synchronize(&mut ui, &state);
    assert_eq!(ui.picker.as_ref(), Some(&picker));
    let direction_id = control_id(
        &picker.context,
        &format!("direction:{generation}:{:?}", SyncMode::SendOnly),
    );
    let consent_id = control_id(&picker.context, &format!("relinquished:{generation}"));
    let direction = control_metadata(&ui, &direction_id);
    assert!(matches!(
        direction.role,
        iced_winit::accessibility::ControlRole::RadioButton
    ));
    assert!(matches!(direction.toggled, Some(true)));
    let consent = control_metadata(&ui, &consent_id);
    assert!(matches!(
        consent.role,
        iced_winit::accessibility::ControlRole::CheckBox
    ));
    assert!(matches!(consent.toggled, Some(true)));
    let unknown = control_metadata(&ui, "unrelated-control");
    assert!(matches!(
        unknown.role,
        iced_winit::accessibility::ControlRole::Button
    ));
    assert!(unknown.toggled.is_none());
    // State remains perceivable while neither disabled control can dispatch.
    assert!(
        target(
            &ui,
            &state,
            &Message::Direction(generation, SyncMode::SendOnly)
        )
        .is_none()
    );
    assert!(target(&ui, &state, &Message::Relinquished(generation, false)).is_none());
}
