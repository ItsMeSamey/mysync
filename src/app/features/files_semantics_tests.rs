//! Actual Files reducer/widget checks; prepared, not executed.
use super::*;
use iced::advanced::widget::operation::Operation;
use iced::{Rectangle, Renderer, Size};
use iced_winit::accessibility::{SemanticField, SemanticGroup, SemanticRoleControl, SemanticText};
use std::any::Any;

fn ready() -> State {
    super::super::tests::ready()
}

#[test]
fn files_semantic_targets_keep_remove_confirmation_and_reject_form_aba() {
    let mut state = ready();
    let id = state.snapshot.as_ref().unwrap().sets[0].id.clone();
    let begin = target(&state, &Message::AskRemove(id.clone())).unwrap();
    assert!(matches!(begin.resolve(&state), Some(Message::AskRemove(value)) if value == id));
    assert!(target(&state, &Message::ConfirmRemove).is_none());
    drop(update(&mut state, Message::AskRemove(id)));
    let confirm = target(&state, &Message::ConfirmRemove).unwrap();
    assert!(matches!(
        confirm.clone().resolve(&state),
        Some(Message::ConfirmRemove)
    ));
    drop(update(&mut state, Message::CancelRemove));
    assert!(confirm.resolve(&state).is_none());
    drop(update(&mut state, Message::Add));
    let cancel = target(&state, &Message::CancelDraft).unwrap();
    drop(update(&mut state, Message::CancelDraft));
    drop(update(&mut state, Message::Add));
    assert!(
        cancel.resolve(&state).is_none(),
        "same-looking reopened form is a new occurrence"
    );
}

#[test]
fn files_semantic_name_keeps_background_editing_and_rejects_replacement() {
    let mut state = ready();
    drop(update(&mut state, Message::Add));
    let _ticket = admit(&mut state, "Syncing folder", false).unwrap();
    let name = semantic_field_target(&state, SemanticFieldId::Name).unwrap();
    assert!(semantic_field_enabled(&state, &name));
    let message = semantic_field_resolve(&state, name.clone(), "Photos \u{e9}".into()).unwrap();
    drop(update(&mut state, message));
    assert_eq!(state.draft.as_ref().unwrap().name, "Photos \u{e9}");
    assert!(semantic_field_resolve(&state, name, "stale".into()).is_none());
    let current = semantic_field_target(&state, SemanticFieldId::Name).unwrap();
    let mut replacement = state.context.clone().unwrap();
    replacement.generation += 1;
    drop(set_context(&mut state, Some(replacement)));
    assert!(semantic_field_resolve(&state, current, "wrong account".into()).is_none());
}

#[test]
fn files_semantic_unavailable_group_can_only_be_deselected_and_noop_keeps_revision() {
    let mut state = render_fixture(RenderFixture::UnavailableGroup);
    let id = "b".repeat(64);
    let deselect = target(&state, &Message::ToggleGroup(id.clone(), false)).unwrap();
    let message = deselect.resolve(&state).unwrap();
    drop(update(&mut state, message));
    assert!(!state.draft.as_ref().unwrap().groups.contains(&id));
    assert!(target(&state, &Message::ToggleGroup(id, true)).is_none());
    let before = semantic_revision(&state);
    let unchanged = state.draft.as_ref().unwrap().name.clone();
    drop(update(&mut state, Message::NameChanged(unchanged)));
    assert!(before == semantic_revision(&state));
    let mut stopped = State::default();
    let before = semantic_revision(&stopped);
    drop(update(&mut stopped, Message::Tick));
    assert!(before == semantic_revision(&stopped));
}

#[derive(Default)]
struct Probe {
    controls: Vec<(String, ControlRole, bool, Option<bool>)>,
    fields: Vec<(String, bool)>,
    groups: Vec<String>,
    text: Vec<(String, bool)>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
        if let Some(control) = value.downcast_ref::<SemanticRoleControl>() {
            self.controls.push((
                control.control.label.clone(),
                control.role,
                control.control.enabled,
                control.toggled,
            ));
        }
        if let Some(field) = value.downcast_ref::<SemanticField>() {
            self.fields.push((field.label.clone(), field.enabled));
        }
        if let Some(group) = value.downcast_ref::<SemanticGroup>() {
            self.groups.push(group.label.clone());
        }
        if let Some(text) = value.downcast_ref::<SemanticText>() {
            self.text.push((text.value.clone(), text.announce));
        }
    }
}
fn inspect(state: &State, owner: &Accessibility, size: Size, renderer: &mut Renderer) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        view_at_width(state, owner, None, size.width < 720.0),
        size,
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    probe
}

#[tokio::test]
async fn long_sharing_names_reflow_inside_enabled_and_disabled_buttons() {
    use iced::advanced::{layout::Limits, widget::Tree};
    let renderer = <Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    )
    .await
    .expect("existing CPU renderer");
    let state = ready();
    let owner = Accessibility::new();
    let limits = Limits::new(Size::ZERO, Size::new(180.0, f32::INFINITY));
    for enabled in [true, false] {
        for stop in [false, true] {
            let measure = |name: &str| {
                let (prefix, message) = if stop {
                    (
                        "Stop sharing with",
                        Message::ReviewUnsharing("set".into(), "group".into()),
                    )
                } else {
                    (
                        "Share with",
                        Message::ReviewSharing("set".into(), "group".into()),
                    )
                };
                let mut widget = control(
                    &state,
                    &owner,
                    "group-action",
                    &format!("{prefix} {name}"),
                    enabled,
                    message,
                );
                let mut tree = Tree::new(&widget);
                widget
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits)
                    .size()
            };
            let short = measure(&"W".repeat(32));
            let long = measure(&"W".repeat(128));
            assert!(long.width <= limits.max().width);
            assert!(
                long.height > short.height,
                "longer unbroken names must get more lines"
            );
        }
    }
}

#[tokio::test]
async fn equally_named_groups_have_distinct_sharing_button_labels() {
    let mut renderer = <Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    )
    .await
    .expect("existing CPU renderer");
    let mut state = ready();
    let account = state.context.as_ref().unwrap().account_id.clone();
    let snapshot = state.snapshot.as_mut().unwrap();
    state
        .expanded_folder_details
        .insert(snapshot.sets[0].id.clone());
    let ids = ["12345678-primary-0123", "12345678-other-0123"];
    snapshot.groups = ids
        .map(|id| GroupRecord {
            id: id.into(),
            name: "Team".into(),
            created_at: 1,
            resources: vec![],
            members: vec![centeral_sdk::protocol::GroupMember {
                public_key: account.clone(),
                role: centeral_sdk::protocol::GroupRole::Admin,
            }],
        })
        .to_vec();
    let missing = "12345678-no-longer-present-0123";
    snapshot.sets[0].group_ids = vec![ids[0].into(), ids[1].into(), missing.into()];
    let owner = Accessibility::new();
    for width in [520.0, 900.0] {
        let probe = inspect(&state, &owner, Size::new(width, 800.0), &mut renderer);
        let summary = format!(
            "Saved sharing requirements: Your devices + Team ({}), Team ({}), Group {missing}.",
            ids[0], ids[1]
        );
        assert!(
            probe
                .groups
                .iter()
                .any(|description| description.contains(&summary))
        );
        let choices: Vec<_> = probe
            .controls
            .iter()
            .filter(|(name, role, enabled, _)| {
                name.starts_with("Share with Team") && *role == ControlRole::Button && *enabled
            })
            .map(|(name, ..)| name.as_str())
            .collect();
        assert_eq!(choices.len(), ids.len());
        for id in ids {
            assert!(choices.contains(&format!("Share with Team\n{id}").as_str()));
        }
    }

    drop(update(&mut state, Message::Add));
    for selected in [None, Some(ids[1])] {
        if let Some(id) = selected {
            let action = target(&state, &Message::ToggleGroup(id.into(), true)).unwrap();
            let message = action.resolve(&state).unwrap();
            drop(update(&mut state, message));
        }
        for width in [520.0, 900.0] {
            let probe = inspect(&state, &owner, Size::new(width, 800.0), &mut renderer);
            for id in ids {
                let expected = (
                    format!("Team\n{id}"),
                    ControlRole::CheckBox,
                    true,
                    Some(selected == Some(id)),
                );
                assert!(probe.controls.contains(&expected));
            }
        }
    }
    // Word-only wrapping can preserve the accessible name but clip an opaque
    // ID visually. Measure the checkbox with its real text and keyboard wrapper.
    let measure = |id: &str| {
        use iced::advanced::{layout::Limits, widget::Tree};
        let mut choice = group_choice(&state, &owner, id, format!("Team\n{id}"), true);
        let mut tree = Tree::new(&choice);
        choice
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &Limits::new(Size::ZERO, Size::new(180.0, f32::INFINITY)),
            )
            .size()
    };
    let short = measure("bbbb");
    let long = measure(&"b".repeat(64));
    assert!(long.width <= 180.0 && long.height > short.height);

    state.snapshot.as_mut().unwrap().groups[1].members.clear();
    let probe = inspect(&state, &owner, Size::new(520.0, 480.0), &mut renderer);
    assert!(probe.controls.contains(&(
        format!("Team - admin access unavailable\n{}", ids[1]),
        ControlRole::CheckBox,
        true,
        Some(true)
    )));
    let action = target(&state, &Message::ToggleGroup(ids[1].into(), false)).unwrap();
    let message = action.resolve(&state).unwrap();
    drop(update(&mut state, message));
    assert!(state.draft.as_ref().unwrap().groups.is_empty());
    assert!(target(&state, &Message::ToggleGroup(ids[1].into(), true)).is_none());
}

#[tokio::test]
async fn read_only_group_status_identifies_each_observed_grant() {
    use centeral_sdk::protocol::{GroupMember, GroupRole, ResourceKey};

    let mut renderer = <Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    )
    .await
    .expect("existing CPU renderer");
    let mut state = ready();
    let account = state.context.as_ref().unwrap().account_id.clone();
    let snapshot = state.snapshot.as_mut().unwrap();
    let set_id = snapshot.sets[0].id.clone();
    state.expanded_folder_details.insert(set_id.clone());
    snapshot.groups = [("full", 3), ("partial", 1)]
        .map(|(id, count)| GroupRecord {
            id: id.into(),
            name: "Team".into(),
            created_at: 1,
            members: vec![GroupMember {
                public_key: account.clone(),
                role: GroupRole::Spectator,
            }],
            resources: ["files", "manifest", "entries"]
                .into_iter()
                .take(count)
                .map(|suffix| ResourceKey {
                    app_id: centeralsync_core::APP_ID.into(),
                    resource_id: format!("sync/{set_id}/{suffix}"),
                })
                .collect(),
        })
        .to_vec();
    let owner = Accessibility::new();
    for size in [Size::new(520.0, 480.0), Size::new(900.0, 800.0)] {
        let probe = inspect(&state, &owner, size, &mut renderer);
        for (id, status) in [("full", "Shared"), ("partial", "Sharing needs attention")] {
            let row = (format!("Team · {status}\nGroup ID: {id}"), false);
            assert_eq!(probe.text.iter().filter(|entry| **entry == row).count(), 1);
            assert!(target(&state, &Message::ReviewUnsharing(set_id.clone(), id.into())).is_none());
            assert!(target(&state, &Message::ReviewSharing(set_id.clone(), id.into())).is_none());
        }
    }
    state.snapshot.as_mut().unwrap().discovery_error = Some("offline".into());
    let stale = inspect(&state, &owner, Size::new(520.0, 480.0), &mut renderer);
    assert!(
        !stale
            .text
            .iter()
            .any(|(label, _)| label.starts_with("Team · "))
    );
}

#[test]
fn actual_files_widget_exposes_disabled_actions_group_state_and_optional_name() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("existing CPU renderer");
    let owner = Accessibility::new();
    let state = render_fixture(RenderFixture::UnavailableGroup);
    for size in [Size::new(520.0, 480.0), Size::new(900.0, 800.0)] {
        let probe = inspect(&state, &owner, size, &mut renderer);
        assert!(
            probe
                .fields
                .iter()
                .any(|(name, enabled)| name == "Name (optional)" && *enabled)
        );
        assert!(probe.controls.iter().any(|(name, role, enabled, checked)| {
            name.starts_with("Unavailable group")
                && *role == ControlRole::CheckBox
                && *enabled
                && *checked == Some(true)
        }));
        assert!(
            probe
                .controls
                .iter()
                .any(|(name, _, enabled, _)| name == "Save and sync" && !*enabled)
        );
    }
    let loading = render_fixture(RenderFixture::Loading);
    let probe = inspect(&loading, &owner, Size::new(520.0, 480.0), &mut renderer);
    assert!(
        probe
            .controls
            .iter()
            .any(|(name, _, enabled, _)| name == "Refresh" && !*enabled)
    );
    assert!(!probe.controls.iter().any(|(_, _, enabled, _)| *enabled));
    assert!(
        probe
            .text
            .iter()
            .any(|(value, announce)| value == "Checking saved folders..." && !announce)
    );
    let available = cancel_focus_fixture(1, true);
    let probe = inspect(&available, &owner, Size::new(520.0, 480.0), &mut renderer);
    let identity = format!(
        "Available to set up here for this account: Shared documents. Space ID: {}. Folder access: Read only. Not shared with a group",
        "e".repeat(32)
    );
    assert!(probe.groups.iter().any(|label| label == &identity));
    assert!(
        probe
            .controls
            .iter()
            .any(|(label, role, enabled, _)| label == "Choose local folder"
                && *role == ControlRole::Button
                && *enabled)
    );
    let attached = ready();
    let probe = inspect(&attached, &owner, Size::new(900.0, 800.0), &mut renderer);
    assert!(probe.groups.iter().any(|value| value.contains("Documents")
        && value.contains("/unused/documents")
        && value.contains("Automatic sync every 30 seconds")));
    let foreground = "unsafe relative path received: invalid sync space ID: invalid-id";
    for background in [foreground, "Automatic sync could not reach the recipient"] {
        let mut failed = ready();
        record_error(&mut failed, Some(foreground.into()), None, None);
        record_error(
            &mut failed,
            Some(background.into()),
            Some(BackgroundOperation::Poll),
            None,
        );
        let expected = if background == foreground {
            foreground.to_string()
        } else {
            format!("{foreground}\n\n{background}")
        };
        let probe = inspect(&failed, &owner, Size::new(520.0, 480.0), &mut renderer);
        assert_eq!(
            probe
                .text
                .iter()
                .filter(|(value, announce)| *announce && value == &expected)
                .count(),
            1,
            "the actual error panel preserves distinct failures but announces identical text once"
        );
        assert_eq!(failed.error.as_deref(), Some(foreground));
        assert_eq!(
            failed.background_error.as_ref().unwrap().message,
            background
        );
        assert!(
            probe
                .controls
                .iter()
                .any(|(label, _, enabled, _)| label == "Refresh" && *enabled)
        );
        assert!(
            probe
                .controls
                .iter()
                .any(|(label, _, enabled, _)| label == "Dismiss" && *enabled)
        );
        let dismiss = target(&failed, &Message::DismissError).unwrap();
        let message = dismiss.resolve(&failed).unwrap();
        drop(update(&mut failed, message));
        assert!(failed.error.is_none() && failed.background_error.is_none());
    }
}

#[test]
fn replaced_files_validation_error_revokes_queued_dismiss_before_render() {
    let mut state = ready();
    drop(update(&mut state, Message::Add));
    state.error = Some("Earlier normal failure".into());
    let before = semantic_revision(&state);
    let old = target(&state, &Message::DismissError).unwrap();
    assert!(matches!(
        old.clone().resolve(&state),
        Some(Message::DismissError)
    ));
    let expected = validate_draft(&state).unwrap_err();
    assert_ne!(state.error.as_ref(), Some(&expected));
    assert_eq!(update(&mut state, Message::Save).units(), 0);
    assert_eq!(state.error.as_ref(), Some(&expected));
    assert!(before != semantic_revision(&state));
    assert!(
        old.resolve(&state).is_none(),
        "error A intent cannot dismiss unseen error B"
    );
    let current = target(&state, &Message::DismissError).unwrap();
    let same = semantic_revision(&state);
    assert_eq!(update(&mut state, Message::Save).units(), 0);
    assert!(
        same == semantic_revision(&state),
        "identical ordinary failure is not a new occurrence"
    );
    assert!(matches!(
        current.resolve(&state),
        Some(Message::DismissError)
    ));
}

#[test]
fn files_replacement_notice_revokes_dismiss_with_or_without_report_retirement() {
    let checking_folders = || {
        let mut state = ready();
        state.snapshot.as_mut().unwrap().sets[0].enabled = true;
        state.error = None;
        record_error(
            &mut state,
            Some("Existing background error".into()),
            Some(BackgroundOperation::Poll),
            None,
        );
        state.notice = Some("Earlier notice".into());
        let ticket = admit(&mut state, "Checking folders", false).unwrap();
        state.pending.as_mut().unwrap().background = Some(BackgroundOperation::Poll);
        (state, ticket)
    };

    // Isolate the notice comparison through the same semantic transition used
    // by the reducer. Automatic sync also changes the report revision below.
    let (mut state, _) = checking_folders();
    let old = target(&state, &Message::DismissError).unwrap();
    let before = admission(&state);
    let revision = semantic_revision(&state);
    let _ = transition(&mut state, |state| {
        state.notice = Some("New ordinary notice".into());
        Task::none()
    });
    assert_eq!(state.notice.as_deref(), Some("New ordinary notice"));
    let mut after = admission(&state);
    after.notice = before.notice.clone();
    assert!(before == after, "notice was the sole compared state change");
    assert!(revision != semantic_revision(&state));
    assert!(old.resolve(&state).is_none());
    assert!(target(&state, &Message::DismissError).is_some());

    let (mut state, ticket) = checking_folders();
    let old = target(&state, &Message::DismissError).unwrap();
    let before = admission(&state);
    let revision = semantic_revision(&state);
    let outcome = Outcome {
        sync_runs: Vec::new(),
        snapshot: state.snapshot.clone().unwrap(),
        completion: Completion::Poll,
        notice: Some("New ordinary notice".into()),
        error: Some("Existing background error".into()),
        refresh_failed: false,
    };
    // Completion uses the actual reducer. Drop the admitted SyncAll Task without
    // polling it: this is semantic occurrence evidence, not filesystem/SDK work.
    let task = update(&mut state, Message::Completed(ticket, Ok(outcome)));
    let pending = state
        .pending
        .as_ref()
        .expect("Poll admits an automatic sync");
    assert_eq!(pending.background, Some(BackgroundOperation::Sync));
    assert_eq!(pending.resolves_background, Some(BackgroundOperation::Sync));
    drop(task);
    assert_eq!(state.notice.as_deref(), Some("New ordinary notice"));
    let mut after = admission(&state);
    assert_eq!(
        after.completed_revision,
        before.completed_revision + 1,
        "chaining SyncAll pauses and retires the old report revision exactly once"
    );
    after.notice = before.notice.clone();
    after.completed_revision = before.completed_revision;
    assert!(
        before == after,
        "only notice and the expected report revision change on this reducer path"
    );
    assert!(revision != semantic_revision(&state));
    assert!(old.resolve(&state).is_none());
    assert!(target(&state, &Message::DismissError).is_some());
}
