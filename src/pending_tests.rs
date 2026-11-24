use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

// Exercise the public read-only parser to obtain opaque pending snapshots;
// never fabricate a capability or connect to a Provider for UI reducer tests.
fn pending_fixture(offline: bool) -> PendingSyncCreation {
    pending_fixture_phase(offline, false)
}

fn pending_fixture_phase(offline: bool, ready: bool) -> PendingSyncCreation {
    pending_fixture_nonce(offline, ready, "abababababababababababababababab")
}

fn pending_fixture_nonce(offline: bool, ready: bool, pending_nonce: &str) -> PendingSyncCreation {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "centeralsync-pending-ui-{}-{nonce}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).unwrap();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _owned = Owned(root.clone());
    let engine = SyncEngine::open(root.clone()).unwrap();
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let set = format!(
        r#"{{"id":"{}","name":"Pending fixture","local_root":"/owned/pending-fixture","account_id":{},"group_ids":["{}"],"enabled":true,"resource_creation_pending":true}}"#,
        "a1".repeat(16),
        if offline {
            "null".into()
        } else {
            format!("\"{}\"", "b2".repeat(32))
        },
        "d4".repeat(32)
    );
    let body = if offline {
        format!(
            r#"{{"version":1,"app_id":"{}","entries":[],"offline":[{{"nonce":"{pending_nonce}","set":{set},"root":{{"device":1,"inode":2}},"ancestry":[{{"device":1,"inode":2}}]}}]}}"#,
            centeralsync_core::APP_ID
        )
    } else {
        format!(
            r#"{{"version":1,"app_id":"{}","entries":[{{"nonce":"{pending_nonce}","origin":"create","set":{set},"root":{{"device":1,"inode":2}},"ancestry":[{{"device":1,"inode":2}}],"phase":"{}","original_unconfirmed":null}}],"offline":[]}}"#,
            centeralsync_core::APP_ID,
            if ready { "ready" } else { "hidden" }
        )
    };
    std::fs::write(state.join("pending-creations.json"), body).unwrap();
    assert!(
        engine.sets().is_empty(),
        "pending setups never enter active sets"
    );
    let rows = engine.pending_creations().unwrap();
    assert_eq!(rows.len(), 1);
    rows.into_iter().next().unwrap()
}

fn state_with(expected: &PendingSyncCreation) -> State {
    let (mut state, boot) = super::super::boot();
    drop(boot);
    state.busy = false;
    state.online = true;
    state.account_id = Some("b2".repeat(32));
    state.groups = vec![GroupRecord {
        id: "d4".repeat(32),
        name: "Fixture group".into(),
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: "b2".repeat(32),
            role: centeral_sdk::protocol::GroupRole::Admin,
        }],
        resources: Vec::new(),
        created_at: 0,
    }];
    state.pending_setup.open = true;
    state.pending_setup.items = vec![expected.clone()];
    state.auto_sync.due = Instant::now() + Duration::from_secs(3600);
    state
}

#[test]
fn unreadable_pending_list_preserves_rows_and_blocks_duplicate_creation() {
    let expected = pending_fixture(false);
    let mut state = state_with(&expected);
    observe(&mut state, Err("invalid pending store".into()));
    assert_eq!(state.pending_setup.items, std::slice::from_ref(&expected));
    assert!(!current(&state, &expected, Action::Retry));
    assert!(creation_block(&state, std::path::Path::new("/different/folder")).is_some());
    observe(&mut state, Ok(vec![expected.clone()]));
    assert!(
        creation_block(&state, &expected.set.local_root)
            .unwrap()
            .contains("saved pending setup")
    );
    assert!(creation_block(&state, std::path::Path::new("/different/folder")).is_none());
}

#[test]
fn pending_review_binds_account_and_exact_snapshot_before_dispatch() {
    let expected = pending_fixture(false);
    let mut state = state_with(&expected);
    drop(update(
        &mut state,
        PendingMessage::Review(expected.clone(), Action::Retry),
    ));
    let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
    state.account_id = Some("c3".repeat(32));
    assert_eq!(
        update(&mut state, PendingMessage::Confirm(ticket)).units(),
        0
    );
    assert!(state.pending_setup.operation.is_none());
    state.account_id = expected.set.account_id.clone();
    state.pending_setup.items[0].set.name.push_str(" changed");
    assert_eq!(
        update(&mut state, PendingMessage::Confirm(ticket)).units(),
        0
    );
    assert!(state.pending_setup.operation.is_none());
}

#[test]
fn orphan_cancel_is_local_but_confirmation_captures_current_account() {
    let expected = pending_fixture(true);
    let mut state = state_with(&expected);
    state.online = false;
    state.account_id = None;
    assert!(current(&state, &expected, Action::Cancel));
    assert!(!current(&state, &expected, Action::Retry));
    state.online = true;
    state.account_id = Some("b2".repeat(32));
    drop(update(
        &mut state,
        PendingMessage::Review(expected.clone(), Action::Retry),
    ));
    let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
    state.account_id = Some("c3".repeat(32));
    assert_eq!(
        update(&mut state, PendingMessage::Confirm(ticket)).units(),
        0
    );
    assert!(state.pending_setup.operation.is_none());
}

#[test]
fn orphan_confirmation_rejects_canceled_and_recreated_intent_with_same_set() {
    let reviewed = pending_fixture_nonce(true, false, "abababababababababababababababab");
    let replacement = pending_fixture_nonce(true, false, "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd");
    assert_eq!(reviewed.set, replacement.set);
    assert_ne!(reviewed, replacement);
    let mut state = state_with(&reviewed);
    drop(update(
        &mut state,
        PendingMessage::Review(reviewed.clone(), Action::Retry),
    ));
    let old_ticket = state.pending_setup.review.as_ref().unwrap().ticket;
    observe(&mut state, Ok(vec![replacement.clone()]));
    assert!(!current(&state, &reviewed, Action::Retry));
    assert_eq!(
        update(&mut state, PendingMessage::Confirm(old_ticket)).units(),
        0
    );
    assert!(state.pending_setup.operation.is_none());
    assert_eq!(
        state.pending_setup.items,
        std::slice::from_ref(&replacement)
    );

    drop(update(
        &mut state,
        PendingMessage::Review(replacement, Action::Retry),
    ));
    let new_ticket = state.pending_setup.review.as_ref().unwrap().ticket;
    assert_ne!(new_ticket, old_ticket);
    // Do not poll: Provider-backed confirmation is separately tested in core.
    let admitted = update(&mut state, PendingMessage::Confirm(new_ticket));
    assert!(admitted.units() > 0);
    drop(admitted);
    assert_eq!(state.pending_setup.operation, Some(new_ticket));
}

#[test]
fn admitted_pending_operation_waits_for_matching_result_and_never_retries_automatically() {
    let expected = pending_fixture(false);
    for fails in [false, true] {
        let mut state = state_with(&expected);
        drop(update(
            &mut state,
            PendingMessage::Review(expected.clone(), Action::Retry),
        ));
        let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
        // Do not poll this task: the test qualifies reducer ownership, not a live retry.
        let admitted = update(&mut state, PendingMessage::Confirm(ticket));
        assert!(admitted.units() > 0);
        drop(admitted);
        assert_eq!(state.pending_setup.operation, Some(ticket));
        assert_eq!(
            update(&mut state, PendingMessage::Confirm(ticket)).units(),
            0
        );
        assert_eq!(update(&mut state, PendingMessage::Close).units(), 0);
        let window = iced::window::Id::unique();
        assert!(defer_close(&mut state, window));
        assert_eq!(
            update(
                &mut state,
                PendingMessage::Completed(
                    ticket + 1,
                    Completion {
                        result: Err("stale".into()),
                        loaded: Err("stale".into()),
                    }
                )
            )
            .units(),
            0
        );
        assert_eq!(state.pending_setup.operation, Some(ticket));
        let mut activated = expected.set.clone();
        activated.resource_creation_pending = false;
        drop(update(
            &mut state,
            PendingMessage::Completed(
                ticket,
                Completion {
                    result: if fails {
                        Err("unknown operation outcome".into())
                    } else {
                        Ok(Some(activated.clone()))
                    },
                    loaded: Err("reload unavailable".into()),
                },
            ),
        ));
        assert!(state.pending_setup.operation.is_none());
        assert!(state.pending_setup.review.as_ref().unwrap().consumed);
        assert_eq!(
            update(&mut state, PendingMessage::Confirm(ticket)).units(),
            0
        );
        assert!(!state.online && state.account_id.is_none());
        let outcome = state.pending_setup.outcome.as_deref().unwrap();
        assert!(outcome.contains("reload unavailable"));
        if fails {
            assert!(outcome.contains("unknown operation outcome"));
            assert_eq!(take_completed_close(&mut state), None);
            assert_eq!(state.pending_setup.items, std::slice::from_ref(&expected));
        } else {
            assert!(outcome.contains("setup completed"));
            assert_eq!(take_completed_close(&mut state), Some(window));
            assert!(state.pending_setup.items.is_empty());
            assert_eq!(state.sets, [activated]);
        }
    }
}

#[test]
fn modal_holds_autosync_and_stale_create_completion_cannot_replace_pending() {
    let expected = pending_fixture(false);
    let mut state = state_with(&expected);
    state.auto_sync.pending = true;
    state.auto_sync.due = Instant::now();
    let before = state.pending_setup.items.clone();
    for message in [
        Message::Tick,
        Message::Refresh,
        Message::SyncAll,
        Message::Add,
    ] {
        drop(super::super::update(&mut state, message));
        assert!(!state.busy);
        assert_eq!(state.pending_setup.items, before);
    }
    state.pending_setup.open = false;
    state.auto_sync.pending = false;
    state.form_operation = Some(FormOperation::Saving(7));
    state.busy = true;
    assert_eq!(
        super::super::update(
            &mut state,
            Message::ConfiguredChecked(6, Err("stale failure".into()), Ok(Vec::new()))
        )
        .units(),
        0
    );
    assert_eq!(state.pending_setup.items, before);
    assert_eq!(state.form_operation, Some(FormOperation::Saving(7)));
}

#[test]
fn completion_resets_schedule_only_when_active_scope_changes() {
    let expected = pending_fixture(false);
    for changes_scope in [false, true] {
        let mut state = state_with(&expected);
        drop(update(
            &mut state,
            PendingMessage::Review(expected.clone(), Action::Retry),
        ));
        let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
        drop(update(&mut state, PendingMessage::Confirm(ticket)));
        state.auto_sync.pending = true;
        let generation = state.auto_sync.generation;
        let mut activated = expected.set.clone();
        activated.resource_creation_pending = false;
        let loaded = Loaded {
            pending: Ok(vec![expected.clone()]),
            account_id: state.account_id.clone(),
            sets: if changes_scope {
                vec![activated.clone()]
            } else {
                Vec::new()
            },
            groups: Vec::new(),
            available: Vec::new(),
            online: true,
            error: None,
        };
        drop(super::super::update(
            &mut state,
            Message::Pending(PendingMessage::Completed(
                ticket,
                Completion {
                    result: if changes_scope {
                        Ok(Some(activated))
                    } else {
                        Err("owned failed attempt".into())
                    },
                    loaded: Ok(loaded),
                },
            )),
        ));
        assert_eq!(state.auto_sync.generation != generation, changes_scope);
        assert_eq!(state.auto_sync.pending, !changes_scope);
        assert!(
            !state.busy,
            "no auto-sync starts while the pending modal is open"
        );
    }
}

#[test]
fn pending_sharing_handoff_preserves_failed_creation_draft_and_returns_to_panel() {
    let expected = pending_fixture_phase(false, true);
    let mut state = state_with(&expected);
    state.creating = true;
    state.draft_name = "Retained creation draft".into();
    state.draft_path = Some(expected.set.local_root.clone());
    let group_id = expected.set.group_ids[0].clone();
    assert!(sharing_origin_current(&state, &expected, &group_id));
    let task = update(
        &mut state,
        PendingMessage::Share(expected.clone(), group_id),
    );
    assert!(task.units() > 0);
    drop(task); // Do not poll the read-only Provider review in this reducer test.
    assert!(sharing::active(&state));
    assert!(!state.pending_setup.open);
    assert!(state.creating && state.busy);
    assert_eq!(state.draft_name, "Retained creation draft");
    drop(sharing::cancel_current(&mut state));
    assert!(!sharing::active(&state));
    assert!(state.pending_setup.open && state.creating && !state.busy);
    assert_eq!(state.draft_path, Some(expected.set.local_root));
    assert_eq!(state.draft_name, "Retained creation draft");
}

#[test]
fn pending_confirmation_keeps_both_actions_inside_minimum_window() {
    use iced::advanced::renderer::Headless;
    use iced::advanced::widget::{Id, operation::Focusable};
    #[derive(Default)]
    struct Probe {
        controls: Vec<(Id, Rectangle)>,
        texts: Vec<String>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            if let Some(id) = id {
                self.controls.push((id.clone(), bounds));
            }
        }
        fn text(&mut self, _: Option<&Id>, _: Rectangle, value: &str) {
            self.texts.push(value.to_string());
        }
    }
    let expected = pending_fixture(true);
    for default_font_size in [16.0, 24.0] {
        let mut renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
            iced::Font::default(),
            default_font_size.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        for action in [Action::Retry, Action::Cancel] {
            let mut state = state_with(&expected);
            drop(update(
                &mut state,
                PendingMessage::Review(expected.clone(), action),
            ));
            let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
            let mut ui = iced_runtime::UserInterface::build(
                super::super::view(&state),
                Size::new(520.0, 480.0),
                Default::default(),
                &mut renderer,
            );
            let mut probe = Probe::default();
            ui.operate(&renderer, &mut probe);
            for wanted in [
                format!("sync-pending-back:{ticket}"),
                format!("sync-pending-confirm:{ticket}"),
            ] {
                let bounds: Vec<_> = probe
                    .controls
                    .iter()
                    .filter(|(id, _)| *id == Id::from(wanted.clone()))
                    .map(|(_, bounds)| bounds)
                    .collect();
                assert_eq!(
                    bounds.len(),
                    1,
                    "the actual control must be mounted and keyboard reachable"
                );
                let bounds = bounds[0];
                assert!(
                    bounds.x >= 0.0 && bounds.y >= 0.0 && bounds.width > 0.0 && bounds.height > 0.0
                );
                assert!(bounds.x + bounds.width <= 520.5 && bounds.y + bounds.height <= 480.5);
            }
            assert!(
                probe
                    .texts
                    .iter()
                    .any(|text| text.contains("/owned/pending-fixture"))
            );
            if action == Action::Retry {
                assert!(
                    probe
                        .texts
                        .iter()
                        .any(|text| text.contains(&"b2".repeat(32)))
                );
            } else {
                assert!(
                    probe
                        .texts
                        .iter()
                        .any(|text| text.contains("no grant is revoked"))
                );
                assert!(!probe.texts.iter().any(|text| text.contains("was restored")));
            }
        }
    }
}

pub(super) fn admitted_close_fixture(fails: bool) -> (State, Message) {
    let expected = pending_fixture(false);
    let mut state = state_with(&expected);
    drop(update(
        &mut state,
        PendingMessage::Review(expected.clone(), Action::Retry),
    ));
    let ticket = state.pending_setup.review.as_ref().unwrap().ticket;
    // Model the already-admitted operation without polling a Provider task.
    drop(update(&mut state, PendingMessage::Confirm(ticket)));
    let mut activated = expected.set;
    activated.resource_creation_pending = false;
    let completion = Message::Pending(PendingMessage::Completed(
        ticket,
        Completion {
            result: if fails {
                Err("unknown pending completion".into())
            } else {
                Ok(Some(activated))
            },
            loaded: Err("fixture reload unavailable".into()),
        },
    ));
    (state, completion)
}
