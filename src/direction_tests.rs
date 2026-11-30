use super::*;

fn fixture_set() -> SyncSet {
    SyncSet {
        id: "a1".repeat(16),
        name: "Owned folder".into(),
        local_root: "/owned/direction-fixture".into(),
        account_id: Some("b2".repeat(32)),
        group_ids: Vec::new(),
        enabled: true,
        mode: SyncMode::SendReceive,
        resource_creation_pending: false,
        last_sync_ms: None,
        preserved_copies: Vec::new(),
    }
}
fn fixture_state() -> State {
    let (mut state, boot) = super::super::boot();
    drop(boot);
    let expected = fixture_set();
    state.online = true;
    state.busy = false;
    state.discovering = false;
    state.account_id = expected.account_id.clone();
    state.selected = Some(expected.id.clone());
    state.sets = vec![expected];
    state.auto_sync.due = Instant::now() + Duration::from_secs(3600);
    state
}
fn choose_draft(state: &mut State, mode: SyncMode) {
    let generation = state.form_generation;
    drop(super::super::update(
        state,
        Message::DraftMode(generation, mode),
    ));
}

fn saving_fixture() -> State {
    let mut state = fixture_state();
    let expected = state.sets[0].clone();
    // This models an already-admitted save's reducer state. It does not fabricate
    // a Provider pin or execute the configuration setter.
    state.direction.review = Some(Review {
        ticket: 7,
        expected,
        chosen: SyncMode::SendOnly,
        provider: None,
        phase: Phase::Saving,
        error: None,
        outcome: None,
    });
    state.busy = true;
    state
}

#[test]
fn direction_button_retains_focus_across_bookkeeping_completion() {
    use iced::advanced::renderer::Headless;
    use iced::advanced::widget::{Id, operation::Focusable};
    use iced::keyboard::{self as keys, key};

    #[derive(Default)]
    struct FocusProbe(Vec<Id>);
    impl Operation for FocusProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
            if state.is_focused()
                && let Some(id) = id
            {
                self.0.push(id.clone());
            }
        }
    }

    let mut renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    ))
    .expect("the CPU renderer supports real widget tests");
    let enter = iced::Event::Keyboard(keys::Event::KeyPressed {
        key: keys::Key::Named(key::Named::Enter),
        modified_key: keys::Key::Named(key::Named::Enter),
        physical_key: key::Physical::Code(key::Code::Enter),
        location: keys::Location::Standard,
        modifiers: keys::Modifiers::empty(),
        text: None,
        repeat: false,
    });

    for case in [
        "timestamp", "preserved", "both", "id", "name", "root", "account", "groups", "enabled",
        "mode", "pending",
    ] {
        let bookkeeping = matches!(case, "timestamp" | "preserved" | "both");
        let mut state = fixture_state();
        let original = state.sets[0].clone();
        let original_id = Id::from(control_id(&original));
        let mut ui = iced_runtime::UserInterface::build(
            super::super::view(&state),
            Size::new(560.0, 480.0),
            Default::default(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut iced::advanced::widget::operation::focusable::focus::<()>(original_id.clone()),
        );
        let mut focused = FocusProbe::default();
        ui.operate(&renderer, &mut focused);
        assert_eq!(
            focused.0,
            std::slice::from_ref(&original_id),
            "initial {case}"
        );
        let cache = ui.into_cache();

        // Model already-started background work without polling an external task.
        state.busy = true;
        state.syncing = true;
        let mut ui = iced_runtime::UserInterface::build(
            super::super::view(&state),
            Size::new(560.0, 480.0),
            cache,
            &mut renderer,
        );
        let mut focused = FocusProbe::default();
        ui.operate(&renderer, &mut focused);
        assert_eq!(focused.0, std::slice::from_ref(&original_id), "busy {case}");
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&enter),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(messages.is_empty(), "busy activation: {case}");
        let cache = ui.into_cache();

        let mut completed = original.clone();
        match case {
            "timestamp" => completed.last_sync_ms = Some(123),
            "preserved" => completed.preserved_copies.push("prior-copy".into()),
            "both" => {
                completed.last_sync_ms = Some(456);
                completed.preserved_copies.push("another-copy".into());
            }
            "id" => completed.id = "d4".repeat(16),
            "name" => completed.name = "Renamed folder".into(),
            "root" => completed.local_root = "/owned/other-folder".into(),
            "account" => completed.account_id = Some("e5".repeat(32)),
            "groups" => completed.group_ids.push("group-1".into()),
            "enabled" => completed.enabled = false,
            "mode" => completed.mode = SyncMode::SendOnly,
            "pending" => completed.resource_creation_pending = true,
            _ => unreachable!(),
        }
        let completion = super::super::update(
            &mut state,
            Message::Synced(Ok(SyncOutcome {
                loaded: Loaded {
                    pending: Ok(Vec::new()),
                    account_id: completed.account_id.clone(),
                    sets: vec![completed.clone()],
                    groups: Vec::new(),
                    available: Vec::new(),
                    online: true,
                    error: None,
                },
                report: SyncReport::default(),
                error: None,
            })),
        );
        // A changed sidebar identity may request a passive reveal. Leave it
        // unpolled so this test cannot restore the focus it intends to measure.
        drop(completion);
        assert!(!state.busy && !state.syncing);
        assert_eq!(state.selected.as_deref(), Some(completed.id.as_str()));
        let mut ui = iced_runtime::UserInterface::build(
            super::super::view(&state),
            Size::new(560.0, 480.0),
            cache,
            &mut renderer,
        );
        let mut focused = FocusProbe::default();
        ui.operate(&renderer, &mut focused);
        if bookkeeping {
            assert_eq!(
                focused.0,
                std::slice::from_ref(&original_id),
                "completed {case}"
            );
        } else {
            assert_ne!(Id::from(control_id(&completed)), original_id, "{case}");
            assert!(focused.0.is_empty(), "changed configuration: {case}");
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&enter),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        if bookkeeping {
            assert!(
                matches!(messages.as_slice(), [Message::Direction(DirectionMessage::Open(set))]
                    if set == &completed && set != &original),
                "activation must carry the complete updated snapshot: {case}"
            );
        } else {
            assert!(messages.is_empty(), "changed configuration activated: {case}");
        }
        // Inspect only: dispatching Open would start the Provider review.
    }
}

#[test]
fn direction_read_cancel_retires_owner_before_late_completion() {
    let mut state = fixture_state();
    let expected = state.sets[0].clone();
    let task = update(&mut state, DirectionMessage::Open(expected.clone()));
    assert!(
        task.units() >= 2,
        "loading review includes immediate Cancel focus and its owned read"
    );
    drop(task); // Do not poll a Provider connection in the reducer test.
    let first = state.direction.review.as_ref().unwrap().ticket;
    assert!(state.busy && state.direction.reading.is_some());
    drop(cancel_current(&mut state));
    assert!(!state.busy && !active(&state) && state.direction.reading.is_none());
    drop(update(&mut state, DirectionMessage::Open(expected)));
    let second = state.direction.review.as_ref().unwrap().ticket;
    assert_ne!(first, second);
    assert_eq!(
        update(
            &mut state,
            DirectionMessage::Prepared(first, Err("late".into()))
        )
        .units(),
        0
    );
    assert_eq!(state.direction.review.as_ref().unwrap().ticket, second);
    assert!(state.busy && state.direction.reading.is_some());
    drop(cancel_current(&mut state));
}

#[test]
fn direction_review_rejects_stale_row_account_and_unfinished_setup() {
    for case in ["selection", "account", "set", "pending"] {
        let mut state = fixture_state();
        let mut expected = state.sets[0].clone();
        match case {
            "selection" => state.selected = Some("other".into()),
            "account" => state.account_id = Some("c3".repeat(32)),
            "set" => state.sets[0].local_root = "/other/folder".into(),
            "pending" => {
                state.sets[0].resource_creation_pending = true;
                expected = state.sets[0].clone();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            update(&mut state, DirectionMessage::Open(expected)).units(),
            0,
            "{case}"
        );
        assert!(!active(&state) && !state.busy);
    }
}

#[test]
fn direction_cannot_confirm_without_owned_provider_pin_or_after_result() {
    let mut state = fixture_state();
    let expected = state.sets[0].clone();
    state.direction.review = Some(Review {
        ticket: 9,
        expected,
        chosen: SyncMode::SendOnly,
        provider: None,
        phase: Phase::Ready,
        error: None,
        outcome: None,
    });
    assert_eq!(update(&mut state, DirectionMessage::Confirm(9)).units(), 0);
    assert_eq!(state.direction.review.as_ref().unwrap().phase, Phase::Ready);
    state.direction.review.as_mut().unwrap().phase = Phase::Settled;
    assert_eq!(
        update(
            &mut state,
            DirectionMessage::Choose(9, SyncMode::ReceiveOnly)
        )
        .units(),
        0
    );
    assert_eq!(update(&mut state, DirectionMessage::Confirm(9)).units(), 0);
}

#[test]
fn direction_save_waits_for_matching_completion_and_preserves_unknown_result() {
    for fails in [false, true] {
        let mut state = saving_fixture();
        let window = iced::window::Id::unique();
        assert!(defer_close(&mut state, window));
        assert_eq!(cancel_current(&mut state).units(), 0);
        assert_eq!(update(&mut state, DirectionMessage::Confirm(7)).units(), 0);
        assert_eq!(
            update(
                &mut state,
                DirectionMessage::Completed(
                    6,
                    Completion {
                        result: Err("stale".into()),
                        loaded: Err("stale".into())
                    }
                )
            )
            .units(),
            0
        );
        assert!(state.busy);
        let mut saved = fixture_set();
        saved.mode = SyncMode::SendOnly;
        drop(update(
            &mut state,
            DirectionMessage::Completed(
                7,
                Completion {
                    result: if fails {
                        Err("unknown save outcome".into())
                    } else {
                        Ok(saved.clone())
                    },
                    loaded: Err("reload unavailable".into()),
                },
            ),
        ));
        assert!(!state.busy && !state.online && state.account_id.is_none());
        let review = state.direction.review.as_ref().unwrap();
        assert_eq!(review.phase, Phase::Settled);
        assert!(
            review
                .error
                .as_deref()
                .unwrap()
                .contains("reload unavailable")
        );
        if fails {
            assert!(
                review
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("unknown save outcome")
            );
            assert_eq!(take_completed_close(&mut state), None);
            assert_eq!(state.sets[0].mode, SyncMode::SendReceive);
        } else {
            assert!(
                review
                    .outcome
                    .as_deref()
                    .unwrap()
                    .contains("Direction saved")
            );
            assert_eq!(take_completed_close(&mut state), Some(window));
            assert_eq!(state.sets[0], saved);
        }
        assert_eq!(update(&mut state, DirectionMessage::Confirm(7)).units(), 0);
    }
}

#[test]
fn direction_completion_resets_active_sync_scope_but_modal_blocks_new_work() {
    let mut state = saving_fixture();
    let generation = state.auto_sync.generation;
    state.auto_sync.pending = true;
    let mut saved = fixture_set();
    saved.mode = SyncMode::SendOnly;
    let loaded = Loaded {
        pending: Ok(Vec::new()),
        account_id: saved.account_id.clone(),
        sets: vec![saved.clone()],
        groups: Vec::new(),
        available: Vec::new(),
        online: true,
        error: None,
    };
    drop(super::super::update(
        &mut state,
        Message::Direction(DirectionMessage::Completed(
            7,
            Completion {
                result: Ok(saved),
                loaded: Ok(loaded),
            },
        )),
    ));
    assert_ne!(state.auto_sync.generation, generation);
    assert!(!state.auto_sync.pending);
    for message in [
        Message::Tick,
        Message::SyncAll,
        Message::Refresh,
        Message::Add,
    ] {
        drop(super::super::update(&mut state, message));
        assert!(!state.busy);
        assert!(active(&state));
    }
}

#[test]
fn creation_and_attach_choose_direction_before_picker_and_keep_it_during_save() {
    let mut state = fixture_state();
    drop(super::super::update(&mut state, Message::Add));
    assert_eq!(state.draft_mode, SyncMode::SendReceive);
    choose_draft(&mut state, SyncMode::ReceiveOnly);
    assert_eq!(
        state.draft_mode,
        SyncMode::SendReceive,
        "a new space cannot receive a nonexistent remote bundle"
    );
    choose_draft(&mut state, SyncMode::SendOnly);
    assert_eq!(state.draft_mode, SyncMode::SendOnly);
    let old_generation = state.form_generation;
    drop(super::super::update(&mut state, Message::CancelAdd));
    let available = AvailableSet {
        can_write: None,
        id: "c3".repeat(16),
        name: "Existing bundle".into(),
        account_id: "b2".repeat(32),
    };
    let task = super::super::update(&mut state, Message::Attach(available.clone()));
    assert!(task.units() > 0);
    drop(task);
    assert!(
        state.creating && !state.busy && state.form_operation.is_none(),
        "Attach opens the form, never an implicit picker/sync"
    );
    drop(super::super::update(
        &mut state,
        Message::DraftMode(old_generation, SyncMode::SendOnly),
    ));
    assert_eq!(
        state.draft_mode,
        SyncMode::SendReceive,
        "a retained mode action cannot retarget the new attachment form"
    );
    assert_eq!(
        state.pending_attach.as_ref().map(|row| &row.id),
        Some(&available.id)
    );
    choose_draft(&mut state, SyncMode::ReceiveOnly);
    assert_eq!(state.draft_mode, SyncMode::ReceiveOnly);
    drop(super::super::update(&mut state, Message::ChooseFolder));
    let generation = state.form_generation;
    assert_eq!(
        state.form_operation,
        Some(FormOperation::Choosing(generation))
    );
    choose_draft(&mut state, SyncMode::SendReceive);
    assert_eq!(
        state.draft_mode,
        SyncMode::ReceiveOnly,
        "chooser owns the captured mode"
    );
    drop(super::super::update(
        &mut state,
        Message::FolderChosen(generation, Some("/owned/chosen-folder".into())),
    ));
    assert_eq!(
        state.form_operation,
        Some(FormOperation::Saving(generation))
    );
    choose_draft(&mut state, SyncMode::SendOnly);
    assert_eq!(
        state.draft_mode,
        SyncMode::ReceiveOnly,
        "save ownership cannot retarget the direction"
    );
}

#[test]
fn minimum_direction_review_keeps_footer_labels_visible_and_warns_about_old_clients() {
    use iced::advanced::renderer::Headless;
    use iced::advanced::widget::{Id, operation::Focusable};
    #[derive(Default)]
    struct Probe {
        texts: Vec<(String, Rectangle)>,
        cancel: Option<Rectangle>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
            self.texts.push((value.into(), bounds));
        }
        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            if id == Some(&Id::new("sync-direction-cancel:7")) {
                self.cancel = Some(bounds);
            }
        }
    }
    let mut state = saving_fixture();
    state.busy = false;
    let review = state.direction.review.as_mut().unwrap();
    review.phase = Phase::Settled;
    review.error = Some("Owned save failed; review again".into());
    for font in [16.0, 24.0] {
        let mut renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
            iced::Font::default(),
            font.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut ui = iced_runtime::UserInterface::build(
            super::super::view(&state),
            Size::new(520.0, 480.0),
            Default::default(),
            &mut renderer,
        );
        let mut probe = Probe::default();
        ui.operate(&renderer, &mut probe);
        let cancel = probe
            .cancel
            .expect("Cancel remains an actual keyboard control after failure");
        assert!(cancel.y >= 0.0 && cancel.y + cancel.height <= 480.5);
        for label in ["Close review", "Save this direction"] {
            let rows: Vec<_> = probe
                .texts
                .iter()
                .filter(|(text, _)| text == label)
                .collect();
            assert_eq!(rows.len(), 1);
            let bounds = rows[0].1;
            assert!(
                bounds.x >= 0.0
                    && bounds.x + bounds.width <= 520.5
                    && bounds.y >= 0.0
                    && bounds.y + bounds.height <= 480.5
            );
        }
        assert!(
            probe
                .texts
                .iter()
                .any(|(text, _)| text.contains("Older CenteralSync versions cannot open"))
        );
        assert!(
            probe
                .texts
                .iter()
                .any(|(text, _)| text.contains("does not downgrade"))
        );
        assert!(
            probe
                .texts
                .iter()
                .any(|(text, _)| text.contains("/owned/direction-fixture"))
        );
    }
}

pub(super) fn admitted_close_fixture(fails: bool) -> (State, Message) {
    let state = saving_fixture();
    let mut saved = fixture_set();
    saved.mode = SyncMode::SendOnly;
    (
        state,
        Message::Direction(DirectionMessage::Completed(
            7,
            Completion {
                result: if fails {
                    Err("unknown direction completion".into())
                } else {
                    Ok(saved)
                },
                loaded: Err("fixture refresh unavailable".into()),
            },
        )),
    )
}
