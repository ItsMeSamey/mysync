//! Prepared actual-widget/form and final-operation checks; no native permit fabrication.
use super::*;

#[derive(Default)]
struct Probe {
    fields: Vec<(String, FieldValue, Option<FieldSelection>, bool, bool, bool)>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(field) = state.downcast_ref::<SemanticField>() {
            self.fields.push((
                field.label.clone(),
                field.value.clone(),
                field.selection,
                field.enabled,
                field.edit.is_some(),
                field.invalid,
            ));
        }
    }
}
fn renderer() -> Renderer {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("existing CPU renderer")
}
fn inspect(state: &State, renderer: &mut Renderer) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        app::view(state),
        Size::new(1100.0, 800.0),
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    probe
}
#[test]
fn actual_connect_and_protected_forms_export_explicit_values_not_placeholders() {
    let mut renderer = renderer();
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.modal = Some(Modal::Connect);
    state.peer_key_input = "public-fixture".into();
    state.peer_name_input = String::new();
    let normal = inspect(&state, &mut renderer);
    assert!(normal.fields.iter().any(|f| f.0 == "Connection ID"
        && matches!(&f.1,FieldValue::Text{value,..}if value=="public-fixture")));
    assert!(normal.fields.iter().any(|f| f.0 == "Your name · optional"
        && matches!(&f.1,FieldValue::Text{value,..}if value.is_empty())));
    state.modal = Some(Modal::JoinDevice);
    state.invite_code_input = "fixture-capability-DO-NOT-EXPORT".into();
    state.device_name_input = "Desk".into();
    let protected = inspect(&state, &mut renderer);
    assert!(
        protected
            .fields
            .iter()
            .any(|f| f.0 == "Pairing code or scanned QR payload"
                && matches!(f.1, FieldValue::Protected)
                && f.2.is_none()
                && f.3
                && f.4)
    );
    assert!(
        !protected
            .fields
            .iter()
            .any(|f| matches!(&f.1,FieldValue::Text{value,..}if value.contains("DO-NOT-EXPORT")))
    );
    state.modal = Some(Modal::RestoreAccount);
    state.restore_seed_input = "fixture-recovery-DO-NOT-EXPORT".into();
    let restore = inspect(&state, &mut renderer);
    assert!(
        restore.fields.iter().any(|f| f.0 == "Recovery key"
            && matches!(f.1, FieldValue::Protected)
            && f.2.is_none())
    );
}
#[test]
fn actual_stock_cursor_and_graphemes_supply_semantic_selection() {
    let mut editor = EditorState::default();
    editor.select_range(1, 2);
    let (value, selection, windowed) = field_value("e\u{301}😀x", false, &editor);
    assert!(!windowed);
    assert!(
        matches!(value,FieldValue::Text{character_lengths:Some(lengths),..}if lengths==vec![3,4,1])
    );
    assert!(matches!(
        selection,
        Some(FieldSelection {
            anchor: 1,
            focus: 2
        })
    ));
    let (empty, selection, _) = field_value("", false, &editor);
    assert!(
        matches!(empty,FieldValue::Text{value,character_lengths:Some(lengths)}if value.is_empty()&&lengths.is_empty())
    );
    assert!(matches!(
        selection,
        Some(FieldSelection {
            anchor: 0,
            focus: 0
        })
    ));
}
#[test]
fn unrepresentable_units_and_long_normal_values_remain_readable_explicitly() {
    let editor = EditorState::default();
    let huge_unit = format!("a{}", "\u{301}".repeat(130));
    let (value, selection, windowed) = field_value(&huge_unit, false, &editor);
    assert!(!windowed && selection.is_none());
    assert!(matches!(value,FieldValue::Text{value,character_lengths:None}if value==huge_unit));
    let long = "é".repeat(MAX_FIELD_BYTES);
    let (value, selection, windowed) = field_value(&long, false, &editor);
    assert!(windowed && selection.is_none());
    assert!(
        matches!(value,FieldValue::Text{value,character_lengths:None}if value.len()<=MAX_FIELD_BYTES&&!value.is_empty())
    );
}
#[test]
fn field_targets_use_current_modal_pending_close_and_ordinary_messages() {
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.modal = Some(Modal::Connect);
    assert!(
        matches!(FieldId::PeerName.resolve(&state,"visible".into()),Some(Message::PeerNameChanged(value))if value=="visible")
    );
    assert!(
        FieldId::InviteCode
            .resolve(&state, "secret".into())
            .is_none()
    );
    state.pending_operation = Some("Connecting");
    assert!(
        FieldId::PeerName
            .resolve(&state, "visible".into())
            .is_none()
    );
    state.pending_operation = None;
    state.closing_window = Some(iced::window::Id::unique());
    assert!(
        FieldId::PeerName
            .resolve(&state, "visible".into())
            .is_none()
    );
}

#[test]
fn single_line_edits_match_stock_control_filter_and_keep_unicode() {
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.modal = Some(Modal::Connect);
    let value = "A\n\r\t\0\u{7f}e\u{301}😀東京".to_owned();
    assert!(
        matches!(FieldId::PeerName.resolve(&state,value),Some(Message::PeerNameChanged(value))if value=="Ae\u{301}😀東京")
    );
    state.modal = Some(Modal::JoinDevice);
    assert!(
        matches!(FieldId::InviteCode.resolve(&state,"synthetic\n\tcode".into()),Some(Message::InviteCodeChanged(value))if value=="syntheticcode")
    );
    assert!(
        FieldId::InviteCode
            .resolve(&state, "x".repeat(MAX_FIELD_BYTES + 1))
            .is_none()
    );
}
#[test]
fn final_selection_checks_current_editor_and_epoch_before_consuming() {
    let identity = OpaqueId::new();
    let occurrence = OpaqueId::new();
    let epoch = OpaqueId::new();
    let expected = FieldSelection {
        anchor: 0,
        focus: 0,
    };
    let target = SelectionTarget {
        id: FieldId::PeerName,
        identity,
        occurrence,
        expected_value: "abc".into(),
        expected_selection: expected,
        desired: FieldSelection {
            anchor: 1,
            focus: 2,
        },
    };
    let mut current = CurrentField {
        id: FieldId::PeerName,
        identity,
        occurrence,
        epoch,
        enabled: true,
        value: "abc".into(),
        selection: expected,
        requested: None,
    };
    let calls = std::cell::Cell::new(0);
    let consume = || {
        calls.set(calls.get() + 1);
        true
    };
    assert!(!apply_selection(
        &mut current,
        &target,
        epoch,
        || false,
        consume
    ));
    assert_eq!(calls.get(), 0);
    current.value = "changed".into();
    assert!(!apply_selection(
        &mut current,
        &target,
        epoch,
        || true,
        consume
    ));
    assert_eq!(calls.get(), 0);
    current.value = "abc".into();
    current.selection = FieldSelection {
        anchor: 1,
        focus: 1,
    };
    assert!(!apply_selection(
        &mut current,
        &target,
        epoch,
        || true,
        consume
    ));
    assert_eq!(calls.get(), 0);
    current.selection = expected;
    current.enabled = false;
    assert!(!apply_selection(
        &mut current,
        &target,
        epoch,
        || true,
        consume
    ));
    assert_eq!(calls.get(), 0);
    current.enabled = true;
    assert!(apply_selection(
        &mut current,
        &target,
        epoch,
        || true,
        consume
    ));
    assert_eq!(calls.get(), 1);
    let desired = current.requested.expect("exact final gate");
    let mut editor = EditorState::default();
    editor.select_range(desired.anchor, desired.focus);
    assert!(matches!(
        editor_selection(&editor, &Value::new("abc")),
        FieldSelection {
            anchor: 1,
            focus: 2
        }
    ));
    // Production supplies ActionPermit::consume; this check injects only its
    // final call boundary and does not manufacture a native admission.
}

#[test]
fn generic_child_widget_applies_selection_only_at_live_matching_editor() {
    // Uses the production CurrentField operation and actual stock editor tree.
    // The injected consume boundary is not an ActionPermit or native admission.
    #[derive(Default)]
    struct Capture {
        target: Option<SelectionTarget>,
    }
    impl Operation for Capture {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
            if let Some(field) = state.downcast_ref::<CurrentField>() {
                self.target = Some(SelectionTarget {
                    id: field.id.clone(),
                    identity: field.identity,
                    occurrence: field.occurrence,
                    expected_value: field.value.clone(),
                    expected_selection: field.selection,
                    desired: FieldSelection {
                        anchor: 1,
                        focus: 2,
                    },
                });
            }
        }
    }
    struct Apply {
        target: SelectionTarget,
        epoch: OpaqueId,
        broker: Weak<Broker>,
        consumes: usize,
        applied: bool,
    }
    impl Operation for Apply {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
            let Some(field) = state.downcast_mut::<CurrentField>() else {
                return;
            };
            let live = live_epoch(&self.broker, self.epoch);
            self.applied = apply_selection(
                field,
                &self.target,
                self.epoch,
                || live,
                || {
                    self.consumes += 1;
                    true
                },
            );
        }
    }
    let mut renderer = renderer();
    let mut owner = Accessibility::new();
    let epoch = owner.epoch;
    let broker = Arc::downgrade(&owner.broker);
    let input: TextInput<'_, String, Theme, Renderer> =
        iced::widget::text_input("not the value", "abc").on_input(|value| value);
    let content = input_with(
        owner_for(&owner),
        FieldId::PeerName,
        FieldDescription {
            keyboard_id: "generic-test".into(),
            label: "Actual name",
            value: "abc",
            enabled: true,
            required: false,
            protected: false,
            invalid: true,
        },
        input,
    );
    let mut ui = iced_runtime::UserInterface::build(
        content,
        Size::new(420.0, 80.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut capture = Capture::default();
    ui.operate(&renderer, &mut capture);
    let target = capture.target.expect("actual current editor");
    let mut apply = Apply {
        target: target.clone(),
        epoch,
        broker: broker.clone(),
        consumes: 0,
        applied: false,
    };
    ui.operate(&renderer, &mut apply);
    assert!(apply.applied);
    assert_eq!(apply.consumes, 1);
    let mut after = Probe::default();
    ui.operate(&renderer, &mut after);
    assert!(after.fields.iter().any(|f| f.0 == "Actual name"
        && f.5
        && matches!(
            f.2,
            Some(FieldSelection {
                anchor: 1,
                focus: 2
            })
        )));
    // Cursor moved without a reducer/frame: the old expected cursor is rejected.
    let mut stale_cursor = Apply {
        target,
        epoch,
        broker: broker.clone(),
        consumes: 0,
        applied: false,
    };
    ui.operate(&renderer, &mut stale_cursor);
    assert!(!stale_cursor.applied);
    assert_eq!(stale_cursor.consumes, 0);
    let mut current = Capture::default();
    ui.operate(&renderer, &mut current);
    let before_replacement = current.target.unwrap();
    let cache = ui.into_cache();
    let replacement: TextInput<'_, String, Theme, Renderer> =
        iced::widget::text_input("not the value", "xyz").on_input(|value| value);
    let replacement = input_with(
        owner_for(&owner),
        FieldId::PeerName,
        FieldDescription {
            keyboard_id: "generic-test".into(),
            label: "Actual name",
            value: "xyz",
            enabled: true,
            required: false,
            protected: false,
            invalid: false,
        },
        replacement,
    );
    let mut ui = iced_runtime::UserInterface::build(
        replacement,
        Size::new(420.0, 80.0),
        cache,
        &mut renderer,
    );
    let mut replaced = Capture::default();
    ui.operate(&renderer, &mut replaced);
    let replacement_target = replaced.target.unwrap();
    assert!(replacement_target.identity == before_replacement.identity);
    assert!(replacement_target.occurrence == before_replacement.occurrence);
    assert!(replacement_target.expected_value == "xyz");
    let mut stale_value = Apply {
        target: before_replacement,
        epoch,
        broker: broker.clone(),
        consumes: 0,
        applied: false,
    };
    ui.operate(&renderer, &mut stale_value);
    assert!(!stale_value.applied);
    assert_eq!(stale_value.consumes, 0);
    owner.invalidate(); // Keep the old built UI intentionally, as a delayed task may.
    let mut stale_owner = Apply {
        target: replacement_target,
        epoch,
        broker,
        consumes: 0,
        applied: false,
    };
    ui.operate(&renderer, &mut stale_owner);
    assert!(!stale_owner.applied);
    assert_eq!(stale_owner.consumes, 0);
}

#[test]
fn actual_pending_modal_keeps_readable_fields_but_blocks_editor_operations() {
    #[derive(Default)]
    struct InspectPending {
        fields: Vec<(String, FieldValue, bool, bool, bool)>,
        private_probes: usize,
    }
    impl Operation for InspectPending {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&Id>,
            _: Rectangle,
            state: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            state.focus();
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
            if let Some(current) = state.downcast_mut::<CurrentField>() {
                self.private_probes += 1;
                current.requested = Some(FieldSelection {
                    anchor: 1,
                    focus: 2,
                });
            }
            if let Some(field) = state.downcast_ref::<SemanticField>() {
                self.fields.push((
                    field.label.clone(),
                    field.value.clone(),
                    field.enabled,
                    field.focused,
                    field.edit.is_some(),
                ));
            }
        }
    }
    let mut renderer = renderer();
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.modal = Some(Modal::Connect);
    state.peer_key_input = "public-fixture".into();
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut initial = Probe::default();
    ui.operate(&renderer, &mut initial);
    assert!(
        initial
            .fields
            .iter()
            .any(|f| f.0 == "Connection ID" && f.3 && f.4)
    );
    let cache = ui.into_cache();
    state.pending_operation = Some("Sending connection request");
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        cache,
        &mut renderer,
    );
    let mut disabled = InspectPending::default();
    ui.operate(&renderer, &mut disabled);
    assert_eq!(
        disabled.private_probes, 0,
        "disabled wrapper must suppress the private selection mutation marker"
    );
    assert!(disabled.fields.iter().any(|f| f.0 == "Connection ID"
        && matches!(&f.1,FieldValue::Text{value,..}if value=="public-fixture")
        && !f.2
        && !f.3
        && !f.4));
    let cache = ui.into_cache();
    state.pending_operation = None;
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        cache,
        &mut renderer,
    );
    let mut restored = Probe::default();
    ui.operate(&renderer, &mut restored);
    let original = initial
        .fields
        .iter()
        .find(|f| f.0 == "Connection ID")
        .unwrap();
    let current = restored
        .fields
        .iter()
        .find(|f| f.0 == "Connection ID")
        .unwrap();
    assert!(current.3 && current.4);
    assert!(
        current.2 == original.2,
        "blocked selection probe did not mutate actual editor"
    );
    let cache = ui.into_cache();
    state.modal = Some(Modal::JoinDevice);
    state.pending_operation = Some("Linking device");
    state.invite_code_input = "synthetic-protected-capability".into();
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        cache,
        &mut renderer,
    );
    let mut protected = InspectPending::default();
    ui.operate(&renderer, &mut protected);
    assert_eq!(protected.private_probes, 0);
    assert!(
        protected
            .fields
            .iter()
            .any(|f| f.0 == "Pairing code or scanned QR payload"
                && matches!(f.1, FieldValue::Protected)
                && !f.2
                && !f.3
                && !f.4)
    );
    assert!(!protected.fields.iter().any(
        |f| matches!(&f.1,FieldValue::Text{value,..}if value.contains("synthetic-protected"))
    ));
}

// Add to existing fields_tests.rs. Prepared only; same CPU widget harness.
#[test]
fn actual_long_normal_field_is_explicit_readonly_excerpt_without_changing_ordinary_editing() {
    #[derive(Default)]
    struct BoundaryProbe {
        normal: Option<(String, String, bool, bool, bool)>,
    }
    impl Operation for BoundaryProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
            if let Some(field) = state.downcast_ref::<SemanticField>()
                && field.label.starts_with("Your name")
                && let FieldValue::Text { value, .. } = &field.value
            {
                self.normal = Some((
                    field.label.clone(),
                    value.clone(),
                    field.read_only,
                    field.edit.is_some(),
                    field.invalid,
                ));
            }
        }
    }
    let mut renderer = renderer();
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.modal = Some(Modal::Connect);
    let full = "é".repeat(MAX_FIELD_BYTES);
    // The actual ordinary reducer still accepts its original input domain; the
    // AT representation bound is not silently imposed on normal keyboard input.
    let _ = app::update(&mut state, Message::PeerNameChanged(full.clone()));
    assert_eq!(state.peer_name_input, full);
    state.modal_error = Some("Peer network unavailable".into());
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = BoundaryProbe::default();
    ui.operate(&renderer, &mut probe);
    let (label, value, read_only, has_edit, invalid) = probe.normal.expect("actual normal field");
    assert!(label.contains("readable prefix only"));
    assert_eq!(value.len(), MAX_FIELD_BYTES);
    assert!(read_only && !has_edit);
    assert!(!invalid); // network error is not a field validator
    let cache = ui.into_cache();
    state.peer_name_input = "short actual value".into();
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(520.0, 480.0),
        cache,
        &mut renderer,
    );
    let mut probe = BoundaryProbe::default();
    ui.operate(&renderer, &mut probe);
    let (label, value, read_only, has_edit, invalid) = probe.normal.unwrap();
    assert!(!label.contains("prefix"));
    assert_eq!(value, "short actual value");
    assert!(!read_only && has_edit && !invalid);
}
