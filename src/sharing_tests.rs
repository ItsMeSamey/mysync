//! Reducer/Task ownership regressions. No Provider, disk fixture or mutation is executed.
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
