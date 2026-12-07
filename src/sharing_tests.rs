//! UI and task ownership regressions. No Provider or sync mutation is executed.
use super::*;
use futures::StreamExt;

fn fixture(phase: Phase) -> State {
    let mut state = admitted_sharing_fixture_for_test();
    state.sharing.session.as_mut().unwrap().phase = phase;
    state.busy = matches!(phase, Phase::Reading | Phase::Applying);
    state
}

fn ticket(state: &State) -> u64 {
    state.sharing.session.as_ref().unwrap().ticket
}

#[test]
fn review_requires_selected_exact_saved_set_account_and_current_admin() {
    let state = fixture(Phase::Ready);
    let session = state.sharing.session.as_ref().unwrap();
    let expected = session.expected.clone();
    let group = session.group_id.clone();
    assert!(reviewable(&state, &expected, &group));
    for mutation in 0..10 {
        let mut changed = fixture(Phase::Ready);
        match mutation {
            0 => changed.selected = Some("different-selection".into()),
            1 => changed.account_id = Some("different-account".into()),
            2 => changed.account_id = None,
            3 => changed.sets[0].local_root = PathBuf::from("replacement-folder"),
            4 => changed.sets.push(changed.sets[0].clone()),
            5 => changed.groups.push(changed.groups[0].clone()),
            6 => changed.groups[0].members[0].role = GroupRole::Member,
            7 => changed.groups[0].members.clear(),
            8 => {
                let duplicate = changed.groups[0].members[0].clone();
                changed.groups[0].members.push(duplicate);
            }
            _ => changed.online = false,
        }
        assert!(
            !reviewable(&changed, &expected, &group),
            "mutation {mutation}"
        );
        changed.sharing.session = None;
        let task = update(
            &mut changed,
            SharingMessage::Review(expected.clone(), group.clone()),
        );
        assert_eq!(task.units(), 0);
    }
    let mut receive_only = fixture(Phase::Ready);
    receive_only.sets[0].mode = centeralsync_core::SyncMode::ReceiveOnly;
    assert!(!reviewable(&receive_only, &receive_only.sets[0], &group));
    let mut duplicate_intent = fixture(Phase::Ready);
    duplicate_intent.sets[0].group_ids.push(group.clone());
    assert!(!reviewable(
        &duplicate_intent,
        &duplicate_intent.sets[0],
        &group
    ));
}

#[test]
fn modal_blocks_navigation_loaded_callbacks_and_due_background_sync() {
    for phase in [
        Phase::Reading,
        Phase::Ready,
        Phase::Applying,
        Phase::Settled,
    ] {
        let reviewed = fixture(phase).sets[0].clone();
        for message in [
            Message::Tick,
            Message::SyncAll,
            Message::Refresh,
            Message::Add,
            Message::Select("other".into()),
            Message::Remove(reviewed),
            Message::Loaded(Err("unrelated completion".into())),
        ] {
            let mut state = fixture(phase);
            let now = Instant::now();
            state.auto_sync.pending = true;
            state.auto_sync.due = now;
            let expected = state.sets.clone();
            let selected = state.selected.clone();
            let busy = state.busy;
            let operation = state.operation_label.clone();
            let task = super::super::update_at(&mut state, message, now);
            assert_eq!(task.units(), 0, "phase {phase:?}");
            assert_eq!(state.sets, expected);
            assert_eq!(state.selected, selected);
            assert_eq!(state.busy, busy);
            assert_eq!(state.operation_label, operation);
            assert!(!state.syncing && !state.creating);
            assert!(state.auto_sync.pending);
            assert_eq!(ticket(&state), 41);
            assert_eq!(state.sharing.session.as_ref().unwrap().phase, phase);
        }
    }
}

#[tokio::test]
async fn cancel_aborts_polled_read_and_late_completion_cannot_release_new_review() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let mut state = fixture(Phase::Reading);
    let drops = Arc::new(AtomicUsize::new(0));
    let witness = Dropped(Arc::clone(&drops));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (task, abort) = Task::perform(
        async move {
            let _witness = witness;
            let _ = started_tx.send(());
            std::future::pending::<Result<SyncSharingReview, String>>().await
        },
        |result| Message::Sharing(SharingMessage::Reviewed(41, result.map(Box::new))),
    )
    .abortable();
    state.sharing.reading = Some(abort.abort_on_drop());
    let mut stream = iced_runtime::task::into_stream(task).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! {
            started = started_rx => started.expect("fake read must start"),
            _ = stream.next() => panic!("pending read must not complete"),
        }
    })
    .await
    .expect("fake read must be polled");
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let focus = super::super::update(&mut state, Message::CancelAdd);
    assert_eq!(
        focus.units(),
        1,
        "Cancel retains its origin focus operation"
    );
    drop(focus);
    assert!(!active(&state));
    assert!(!state.busy);
    assert!(state.operation_label.is_none());
    assert!(state.sharing.reading.is_none());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .is_none()
    );
    drop(stream);
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    state = fixture(Phase::Reading);
    state.sharing.sequence = 42;
    state.sharing.session.as_mut().unwrap().ticket = 42;
    state.operation_label = Some("new read owns the busy indicator".into());
    let stale = super::super::update(
        &mut state,
        Message::Sharing(SharingMessage::Reviewed(41, Err("late reply".into()))),
    );
    assert_eq!(stale.units(), 0);
    assert_eq!(ticket(&state), 42);
    assert!(state.busy);
    assert_eq!(
        state.operation_label.as_deref(),
        Some("new read owns the busy indicator")
    );
    assert!(sharing_error_for_test(&state).is_none());
}

#[test]
fn applying_ignores_cancel_duplicate_confirm_and_wrong_completion() {
    let mut state = fixture(Phase::Applying);
    for message in [
        Message::CancelAdd,
        Message::Sharing(SharingMessage::Cancel(41)),
        Message::Sharing(SharingMessage::Confirm(41)),
        Message::Sharing(SharingMessage::Applied(40, Ok(()))),
    ] {
        let task = super::super::update(&mut state, message);
        assert_eq!(task.units(), 0);
        assert_eq!(
            state.sharing.session.as_ref().unwrap().phase,
            Phase::Applying
        );
        assert!(state.busy);
    }
    drop(super::super::update(
        &mut state,
        Message::Sharing(SharingMessage::Applied(41, Err("lost reply".into()))),
    ));
    let error = sharing_error_for_test(&state).unwrap().to_owned();
    assert!(error.contains("lost reply") && error.contains("uncertain"));
    assert!(!state.busy);
    assert_eq!(
        state.sharing.session.as_ref().unwrap().phase,
        Phase::Settled
    );
    for message in [
        SharingMessage::Confirm(41),
        SharingMessage::Applied(41, Ok(())),
        SharingMessage::Reviewed(41, Err("stale read".into())),
    ] {
        assert_eq!(update(&mut state, message).units(), 0);
        assert_eq!(sharing_error_for_test(&state), Some(error.as_str()));
        assert!(state.notice.is_none());
    }
}

#[test]
fn deferred_close_requires_exact_apply_completion_and_failure_remains_visible() {
    for succeeds in [false, true] {
        let mut state = fixture(Phase::Applying);
        let window = iced::window::Id::unique();
        assert!(defer_close(&mut state, window));
        assert_eq!(
            update(&mut state, SharingMessage::Applied(40, Ok(()))).units(),
            0
        );
        assert_eq!(state.sharing.deferred_close, Some(window));
        assert!(take_completed_close(&mut state).is_none());
        drop(update(
            &mut state,
            SharingMessage::Applied(
                41,
                if succeeds {
                    Ok(())
                } else {
                    Err("response missing".into())
                },
            ),
        ));
        assert_eq!(take_completed_close(&mut state), succeeds.then_some(window));
        assert!(take_completed_close(&mut state).is_none());
        assert!(state.sharing.deferred_close.is_none());
        assert_eq!(sharing_error_for_test(&state).is_some(), !succeeds);
        assert!(!defer_close(&mut state, window));
    }
    for phase in [Phase::Reading, Phase::Ready, Phase::Settled] {
        assert!(!defer_close(
            &mut fixture(phase),
            iced::window::Id::unique()
        ));
    }
}

use iced::advanced::widget::{Id, operation::Focusable};
use super::super::tests::apply_focus_task;

type ReviewUi<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;
const REVIEW_SIZE: Size = Size::new(520.0, 480.0);

#[derive(Default)]
struct ReviewProbe {
    text: Vec<(String, Rectangle)>,
    focused: Vec<Id>,
    focusable: Vec<Id>,
    details: Option<(Rectangle, Rectangle, Vector)>,
}

impl Operation for ReviewProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
        self.text.push((value.into(), bounds));
    }

    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if let Some(id) = id {
            self.focusable.push(id.clone());
            if state.is_focused() {
                self.focused.push(id.clone());
            }
        }
    }

    fn scrollable(
        &mut self, id: Option<&Id>, viewport: Rectangle, content: Rectangle,
        translation: Vector, _: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id == Some(&Id::new("sync-sharing-details")) {
            assert!(self.details.replace((viewport, content, translation)).is_none());
        }
    }
}

impl ReviewProbe {
    fn read(ui: &mut ReviewUi<'_>, renderer: &iced::Renderer) -> Self {
        let mut probe = Self::default();
        ui.operate(renderer, &mut probe);
        probe
    }

    fn text(&self, prefix: &str) -> Rectangle {
        let mut hits = self.text.iter().filter(|(text, _)| text.starts_with(prefix));
        let (_, bounds) = hits.next().unwrap_or_else(|| panic!("missing text: {prefix}"));
        assert!(hits.next().is_none(), "duplicate text: {prefix}");
        *bounds
    }
}

fn setup_flow_renderer() -> iced::Renderer {
    use iced::advanced::renderer::Headless;
    futures::executor::block_on(<iced::Renderer as Headless>::new(
        iced::Font::default(), 16.0.into(), Some("tiny-skia"),
    ))
    .unwrap()
}

fn review_input(ui: &mut ReviewUi<'_>, renderer: &mut iced::Renderer, pointer: Option<Rectangle>) -> Vec<Message> {
    use iced::keyboard::{self as keys, key};
    let mut messages = Vec::new();
    let mut clipboard = iced::advanced::clipboard::Null;
    if let Some(bounds) = pointer {
        let _ = ui.update(
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(bounds.center()), renderer, &mut clipboard, &mut messages,
        );
    } else {
        let _ = ui.update(
            &[iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(key::Named::Enter),
                modified_key: keys::Key::Named(key::Named::Enter),
                physical_key: key::Physical::Code(key::Code::Enter),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            mouse::Cursor::Unavailable, renderer, &mut clipboard, &mut messages,
        );
    }
    messages
}

fn assert_silent_confirm(ui: &mut ReviewUi<'_>, renderer: &mut iced::Renderer, ticket: u64) {
    let id = Id::from(format!("sync-sharing-confirm:{ticket}"));
    apply_focus_task(ui, renderer, keyboard::focus(id.clone()));
    let probe = ReviewProbe::read(ui, renderer);
    assert!(!probe.focusable.contains(&id) && !probe.focused.contains(&id));
    assert!(review_input(ui, renderer, None).is_empty());
    assert!(review_input(ui, renderer, Some(probe.text("Share folder with this group"))).is_empty());
}

#[test]
fn setup_flow_active_sharing_orders_review_fields_and_keeps_disabled_footer_fixed() {
    use centeral_sdk::protocol::GroupMember;
    let mut state = fixture(Phase::Ready);
    state.operation_label = None;
    let admin = state.account_id.clone().unwrap();
    let reader = "55".repeat(32);
    let writer = "66".repeat(32);
    state.groups[0].members.extend([
        GroupMember { public_key: reader.clone(), role: GroupRole::Spectator },
        GroupMember { public_key: writer.clone(), role: GroupRole::Member },
    ]);
    let display = state.sharing.session.as_mut().unwrap().description.as_mut().unwrap();
    display.group.group = state.groups[0].clone();
    assert!(state.sharing.session.as_ref().unwrap().capability.is_none());
    let ticket = ticket(&state);
    let mut renderer = setup_flow_renderer();

    for stale in [false, true] {
        if stale {
            // Same account, group ID and admin; only the reviewed audience changed.
            state.groups[0].members[1].public_key = "77".repeat(32);
        }
        let mut ui = ReviewUi::build(super::super::view(&state), REVIEW_SIZE, Default::default(), &mut renderer);
        let initial = ReviewProbe::read(&mut ui, &renderer);
        let prompt = if stale {
            "This review is stale."
        } else {
            "Confirm only if this audience and access are correct."
        };
        let fields = [
            "Review folder sharing".into(),
            format!("Folder: unopened-sharing-fixture\nSpace ID: {}\nAccount: {admin}", state.sets[0].id),
            format!("Group: Reviewed group\nGroup ID: {}", state.groups[0].id),
            "Read & write permits changing and deleting data.".into(),
            "Group members".into(),
            format!("{admin}\nAdmin: read, write and manage this group"),
            format!("{reader}\nRead only"),
            format!("{writer}\nRead & write"),
            "Existing group resources".into(),
            "other.application / existing-data".into(),
            "Folder bundle to share together".into(),
            format!("{} / sync/{}/files\nPublic key: {}", centeralsync_core::APP_ID, state.sets[0].id, "44".repeat(32)),
            format!("{} / sync/{}/manifest\nPublic key: {}", centeralsync_core::APP_ID, state.sets[0].id, "44".repeat(32)),
            format!("{} / sync/{}/entries\nPublic key: {}", centeralsync_core::APP_ID, state.sets[0].id, "44".repeat(32)),
            prompt.into(),
        ];
        let measured: Vec<_> = fields.iter().map(|field| initial.text(field)).collect();
        assert!(measured.windows(2).all(|pair| pair[0].y < pair[1].y));
        let (viewport, content, initial_offset) = initial.details.unwrap();
        assert_eq!(initial_offset.y, 0.0);
        assert!(content.height > viewport.height);
        let cancel = initial.text("Cancel");
        let confirm = initial.text("Share folder with this group");
        assert!(viewport.y + viewport.height <= cancel.y && cancel.y < confirm.y);
        for bounds in [cancel, confirm] {
            assert!(bounds.x >= 0.0 && bounds.y >= 0.0 && bounds.width > 0.0 && bounds.height > 0.0);
            assert!(bounds.x + bounds.width <= REVIEW_SIZE.width + 0.5);
            assert!(bounds.y + bounds.height <= REVIEW_SIZE.height + 0.5);
        }
        let page_count = (content.height / viewport.height).ceil() as usize + 1;
        assert!(viewport.height > 0.0 && page_count <= 32, "bounded fixture viewport");
        let cache = ui.into_cache();
        let pages: Vec<_> = (0..page_count)
            .map(|_| super::super::update(&mut state, Message::PageConfirmation(true)))
            .collect();
        let mut ui = ReviewUi::build(super::super::view(&state), REVIEW_SIZE, cache, &mut renderer);
        for page in pages {
            apply_focus_task(&mut ui, &renderer, page);
        }
        let after = ReviewProbe::read(&mut ui, &renderer);
        let offset = after.details.unwrap().2;
        assert!(offset.y > initial_offset.y);
        assert_eq!(after.text("Cancel"), cancel);
        assert_eq!(after.text("Share folder with this group"), confirm);
        let prompt_bounds = after.text(prompt);
        let prompt_top = prompt_bounds.y - offset.y;
        assert!(prompt_top >= viewport.y && prompt_top + prompt_bounds.height <= viewport.y + viewport.height + 0.5);
        assert_silent_confirm(&mut ui, &mut renderer, ticket);
        apply_focus_task(&mut ui, &renderer, keyboard::focus(format!("sync-sharing-cancel:{ticket}")));
        assert!(matches!(review_input(&mut ui, &mut renderer, None).as_slice(),
            [Message::Sharing(SharingMessage::Cancel(actual))] if *actual == ticket));
    }
}

#[test]
fn setup_flow_nested_sharing_owns_full_ticket_and_returns_to_exact_or_safe_focus() {
    use super::super::pending::{self, PendingMessage};
    let (mut state, [origin, replacement]) = pending::tests::setup_pair_for_sharing();
    state.sharing.sequence = 1 << 32;
    state.discovering = false;
    let group = state.groups[0].id.clone();
    assert_eq!(origin.set, replacement.set);
    assert_ne!(origin, replacement);
    state.creating = true;
    state.draft_name = "Retained failed draft".into();
    state.draft_path = Some(origin.set.local_root.clone());
    state.form_error = Some("Retained setup error".into());
    let sets = state.sets.clone();
    let groups = state.groups.clone();
    let share = format!("sync-pending-sharing:{origin:?}:{group}");
    let mut renderer = setup_flow_renderer();
    let mut focus = super::super::update(&mut state, Message::Pending(PendingMessage::Open));
    let mut prior = None;
    for stale_origin in [false, true] {
        let mut panel = ReviewUi::build(super::super::view(&state), REVIEW_SIZE, Default::default(), &mut renderer);
        apply_focus_task(&mut panel, &renderer, focus);
        assert_eq!(ReviewProbe::read(&mut panel, &renderer).focused, [
            Id::from(if stale_origin { share.clone() } else { "sync-pending-close".into() }),
        ]);
        apply_focus_task(&mut panel, &renderer, keyboard::focus(share.clone()));
        let mut messages = review_input(&mut panel, &mut renderer, None);
        assert!(matches!(messages.as_slice(), [Message::Pending(PendingMessage::Share(row, id))]
            if row == &origin && id == &group));
        drop(panel);
        let reading = super::super::update(&mut state, messages.pop().unwrap());
        assert!(reading.units() > 0);
        drop(reading); // The real read/focus batch is never polled.
        assert!(!pending::active(&state) && state.busy);
        let actual = ticket(&state);
        let mut review = ReviewUi::build(super::super::view(&state), REVIEW_SIZE, Default::default(), &mut renderer);
        assert_silent_confirm(&mut review, &mut renderer, actual);
        apply_focus_task(&mut review, &renderer, keyboard::focus_cycle(None, false));
        let mut messages = review_input(&mut review, &mut renderer, None);
        let full = match messages.as_slice() {
            [Message::Sharing(SharingMessage::Cancel(full))] => *full,
            _ => panic!("expected the single mounted Cancel action: {messages:?}"),
        };
        assert_eq!(full, actual);
        assert!(full > u64::from(u32::MAX));
        drop(review);

        if let Some(old) = prior {
            assert_eq!(full, old + 1);
            let truncated = u64::from(full as u32);
            for stale in [
                SharingMessage::Reviewed(old, Err("late canceled read".into())),
                SharingMessage::Reviewed(truncated, Err("truncated ticket".into())),
                SharingMessage::Confirm(old),
                SharingMessage::Cancel(truncated),
            ] {
                assert_eq!(super::super::update(&mut state, Message::Sharing(stale)).units(), 0);
                let session = state.sharing.session.as_ref().unwrap();
                assert_eq!(session.ticket, full);
                assert_eq!(session.phase, Phase::Reading);
                assert_eq!(session.pending.as_ref(), Some(&origin));
                assert_eq!(session.group_id, group);
                assert!(session.error.is_none() && state.busy && state.sharing.reading.is_some());
                assert_eq!(state.operation_label.as_deref(), Some("Reading folder sharing"));
            }
            pending::observe(&mut state, Ok(vec![replacement.clone()]));
        }
        focus = super::super::update(&mut state, messages.pop().unwrap());
        assert!(!active(&state) && pending::active(&state) && !state.busy);
        assert!(state.sharing.reading.is_none());
        assert_eq!(state.sets, sets);
        assert_eq!(state.groups, groups);
        assert!(state.creating && state.notice.is_none());
        assert_eq!(state.draft_name, "Retained failed draft");
        assert_eq!(state.draft_path.as_ref(), Some(&origin.set.local_root));
        assert_eq!(state.form_error.as_deref(), Some("Retained setup error"));
        prior = Some(full);
    }
    let mut panel = ReviewUi::build(super::super::view(&state), REVIEW_SIZE, Default::default(), &mut renderer);
    apply_focus_task(&mut panel, &renderer, focus);
    assert_eq!(ReviewProbe::read(&mut panel, &renderer).focused, [Id::new("sync-pending-close")]);
}
