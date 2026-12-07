//! Private proposed host regressions for the real Refresh bridge protocol.
//!
//! Attached as a child of accessibility.rs. These exercise real private types
//! and the exact helpers called by WindowBridge; they do not construct a native
//! Adapter/window or claim compositor, AT-client, or screen-reader coverage.
#![forbid(unsafe_code)]

use super::*;

struct Protocol {
    shared: Arc<Shared>,
    handler: Handler,
    _receiver: Receiver,
}

impl Protocol {
    fn new() -> Self {
        let root = NodeId(OpaqueId::new().0);
        let mut node = Node::new(Role::Window);
        node.set_label("CenteralSSH");
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            active: AtomicBool::new(false),
            epoch: AtomicU64::new(1),
            node_leases: Mutex::new(HashMap::new()),
            needs_update: AtomicBool::new(true),
            snapshot: Mutex::new(TreeUpdate {
                nodes: vec![(root, node)],
                tree: Some(TreeInfo::new(root)),
                tree_id: TreeId::ROOT,
                focus: root,
            }),
        });
        let (sender, receiver) = channel(|_| {});
        let mut handler = Handler {
            window: OpaqueId::new(),
            shared: shared.clone(),
            sender,
        };
        assert!(handler.request_initial_tree().is_some());
        Self {
            shared,
            handler,
            _receiver: receiver,
        }
    }

    // Unit-module construction of the actual private protocol, backed by a
    // live Handler/Shared and the actual production record lease. This is not
    // exposed to apps and does not grant a synthetic public/native admission.
    fn permit(&self, record: &Record) -> ActionPermit {
        ActionPermit {
            window: Arc::downgrade(&self.shared),
            epoch: self.shared.epoch.load(Ordering::Acquire),
            node: Arc::downgrade(&record.lease),
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn viewport() -> Rectangle {
    Rectangle {
        x: 0.0,
        y: 0.0,
        width: 320.0,
        height: 200.0,
    }
}

fn description() -> Description {
    Description {
        parent: None,
        order: 0,
        visible: true,
        reveal: Vec::new(),
        kind: SemanticKind::button(),
        key: (OpaqueId::new(), OpaqueId::new()),
        label: "Refresh".to_owned(),
        enabled: true,
        focused: false,
        bounds: Rectangle {
            x: 12.0,
            y: 10.0,
            width: 96.0,
            height: 32.0,
        },
    }
}

fn control(description: &Description) -> SemanticControl {
    SemanticControl {
        identity: description.key.0,
        occurrence: description.key.1,
        label: description.label.clone(),
        enabled: description.enabled,
        focused: description.focused,
        activate: None,
    }
}

fn records_for(description: &Description) -> HashMap<(OpaqueId, OpaqueId), Record> {
    let mut records = HashMap::new();
    reconcile_records(&mut records, std::slice::from_ref(description));
    records
}

fn focus_walk(description: &Description, id: &Id, permit: ActionPermit) -> Walk {
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::Focus,
        data: None,
        text_node: NodeId(0),
        document_ids: Vec::new(),
        permit,
    });
    walk.custom(Some(id), description.bounds, &mut control(description));
    walk
}

#[test]
fn unchanged_record_preserves_admission_but_clones_still_consume_only_once() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let before_id = records[&description.key].id;
    let permit = protocol.permit(&records[&description.key]);
    let clone = permit.clone();

    reconcile_records(&mut records, std::slice::from_ref(&description));

    assert_eq!(records[&description.key].id, before_id);
    assert!(permit.consume());
    assert!(!clone.consume());
}

#[test]
fn disable_then_reenable_cannot_revive_a_queued_record_lease() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let before_id = records[&description.key].id;
    let queued = protocol.permit(&records[&description.key]);
    let mut disabled = description.clone();
    disabled.enabled = false;

    reconcile_records(&mut records, &[disabled]);
    reconcile_records(&mut records, std::slice::from_ref(&description));

    // Keep a stable native node ID while replacing its permission lease.
    assert_eq!(records[&description.key].id, before_id);
    assert!(!queued.consume());
    assert!(protocol.permit(&records[&description.key]).consume());
}

#[test]
fn disappearance_then_return_retires_the_old_node_and_admission() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let before_id = records[&description.key].id;
    let queued = protocol.permit(&records[&description.key]);

    reconcile_records(&mut records, &[]);
    assert!(records.is_empty());
    reconcile_records(&mut records, std::slice::from_ref(&description));

    assert_ne!(records[&description.key].id, before_id);
    assert!(!queued.consume());
    assert!(protocol.permit(&records[&description.key]).consume());
}

#[test]
fn replaced_occurrence_rejects_a_queued_action_even_with_equal_label_and_bounds() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let queued = protocol.permit(&records[&description.key]);
    let mut replacement = description.clone();
    replacement.key.1 = OpaqueId::new();

    reconcile_records(&mut records, std::slice::from_ref(&replacement));

    assert!(!records.contains_key(&description.key));
    assert!(!queued.consume());
    assert!(protocol.permit(&records[&replacement.key]).consume());
}

#[test]
fn changed_current_geometry_retires_the_prior_admission() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let queued = protocol.permit(&records[&description.key]);
    let mut moved = description.clone();
    moved.bounds.x += 16.0;

    reconcile_records(&mut records, std::slice::from_ref(&moved));

    assert!(!queued.consume());
    assert!(protocol.permit(&records[&moved.key]).consume());
}

#[test]
fn actual_handler_deactivation_then_activation_does_not_revive_old_permit() {
    let mut protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let queued = protocol.permit(&records[&description.key]);

    protocol.handler.deactivate_accessibility();
    assert!(protocol.handler.request_initial_tree().is_some());

    assert!(!queued.consume());
    assert!(protocol.permit(&records[&description.key]).consume());
}

#[test]
fn dropping_the_actual_shared_owner_rejects_a_pending_permit() {
    let protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let queued = protocol.permit(&records[&description.key]);

    drop(protocol);

    assert!(!queued.consume());
    // The record remains alive: rejection came from expired window ownership.
    assert_eq!(records.len(), 1);
}

#[test]
fn final_focus_gate_rejects_deactivation_after_the_current_widget_walk() {
    let mut protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let id = Id::new("refresh-focus-test");
    let walk = focus_walk(
        &description,
        &id,
        protocol.permit(&records[&description.key]),
    );
    let (target, permit) = walk
        .focus
        .expect("the current enabled widget supplied its ID");
    let mut applied = None;

    // This is the exact race fixed in proposal03: the tree walk succeeded, but
    // the actual final gate must revalidate before invoking the focus operation.
    protocol.handler.deactivate_accessibility();
    assert!(!apply_current_focus(target, permit, |id| applied = Some(id)));
    assert!(applied.is_none());
}

#[test]
fn current_focus_applies_exact_id_once_and_consumes_its_permit() {
    let protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let id = Id::new("refresh-focus-test");
    let permit = protocol.permit(&records[&description.key]);
    let sibling = permit.clone();
    let walk = focus_walk(&description, &id, permit);
    let (target, permit) = walk
        .focus
        .expect("the current enabled widget supplied its ID");
    let mut applied = None;

    assert!(apply_current_focus(target, permit, |id| applied = Some(id)));
    assert_eq!(applied, Some(id));
    assert!(!sibling.consume());
}

#[test]
fn final_focus_gate_rejects_a_retired_node_after_the_current_widget_walk() {
    let protocol = Protocol::new();
    let description = description();
    let mut records = records_for(&description);
    let id = Id::new("refresh-focus-test");
    let walk = focus_walk(
        &description,
        &id,
        protocol.permit(&records[&description.key]),
    );
    let (target, permit) = walk
        .focus
        .expect("the current enabled widget supplied its ID");
    let mut called = false;

    reconcile_records(&mut records, &[]);

    assert!(!apply_current_focus(target, permit, |_| called = true));
    assert!(!called);
}

#[test]
fn collector_ignores_unopted_text_and_preserves_only_explicit_control_metadata() {
    let description = description();
    let id = Id::new("refresh-opaque-id");
    let mut walk = Walk::new(viewport());
    // Deliberately artificial strings; these are not user data or private files.
    let mut unrelated_text = "unopted-account-fixture / unopted-error-fixture".to_owned();
    walk.custom(Some(&id), description.bounds, &mut unrelated_text);
    assert!(walk.descriptions.is_empty());

    walk.custom(Some(&id), description.bounds, &mut control(&description));

    assert_eq!(walk.descriptions.len(), 1);
    assert_eq!(walk.descriptions[0].label, "Refresh");
    assert!(walk.descriptions[0] == description);
    assert_eq!(format!("{:?}", description.key.0), "OpaqueId(..)");
    // This checks the collector's opt-in boundary. The separate widget tests
    // check that the actual Refresh wrapper supplies its literal label.
}

#[test]
fn current_click_uses_only_the_matching_enabled_callback_once() {
    let protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::Click,
        data: None,
        text_node: NodeId(0),
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    let calls = Arc::new(AtomicU64::new(0));
    let calls_for_callback = calls.clone();
    let mut current = control(&description);
    current.activate = Some(Box::new(move |permit| {
        if !permit.consume() {
            return false;
        }
        let _ = calls_for_callback.fetch_add(1, Ordering::AcqRel);
        true
    }));

    walk.custom(None, description.bounds, &mut current);
    walk.custom(None, description.bounds, &mut current);

    assert!(walk.invoked);
    assert_eq!(calls.load(Ordering::Acquire), 1);
}

#[test]
fn stale_occurrence_and_disabled_current_control_do_not_call_the_publisher() {
    let protocol = Protocol::new();
    let description = description();
    let records = records_for(&description);
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::Click,
        data: None,
        text_node: NodeId(0),
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    let calls = Arc::new(AtomicU64::new(0));
    let calls_for_callback = calls.clone();
    let mut replacement = control(&description);
    replacement.occurrence = OpaqueId::new();
    replacement.activate = Some(Box::new(move |_| {
        let _ = calls_for_callback.fetch_add(1, Ordering::AcqRel);
        true
    }));
    walk.custom(None, description.bounds, &mut replacement);

    let calls_for_callback = calls.clone();
    let mut disabled_description = description.clone();
    disabled_description.enabled = false;
    let mut disabled = control(&disabled_description);
    disabled.activate = Some(Box::new(move |_| {
        let _ = calls_for_callback.fetch_add(1, Ordering::AcqRel);
        true
    }));
    // Match the disabled description exactly to prove the explicit enabled gate.
    walk.dispatch.as_mut().expect("dispatch exists").description = disabled_description;
    walk.custom(None, description.bounds, &mut disabled);

    assert!(!walk.invoked);
    assert_eq!(calls.load(Ordering::Acquire), 0);
}

#[test]
fn off_viewport_control_remains_discoverable_without_activation() {
    let protocol = Protocol::new();
    let mut description = description();
    description.bounds.x = viewport().width + 1.0;
    let records = records_for(&description);
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::Click,
        data: None,
        text_node: NodeId(0),
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    let calls = Arc::new(AtomicU64::new(0));
    let calls_for_callback = calls.clone();
    let mut current = control(&description);
    current.activate = Some(Box::new(move |_| {
        let _ = calls_for_callback.fetch_add(1, Ordering::AcqRel);
        true
    }));

    walk.custom(None, description.bounds, &mut current);

    assert_eq!(walk.descriptions.len(), 1);
    assert!(!walk.descriptions[0].visible);
    assert!(!walk.invoked);
    assert_eq!(calls.load(Ordering::Acquire), 0);
}

#[test]
fn explicit_root_marker_names_application_without_creating_a_control() {
    let mut walk = Walk::new(viewport());
    assert_eq!(walk.root_label(), GENERIC_ROOT_LABEL);
    let mut root = SemanticRoot { label: "Centeral" };
    walk.custom(None, viewport(), &mut root);
    assert_eq!(walk.root_label(), "Centeral");
    assert!(walk.descriptions.is_empty());
    assert_eq!(root_node(walk.root_label()).label(), Some("Centeral"));

    // The existing SSH pilot can keep its own explicit application identity.
    let mut ssh = Walk::new(viewport());
    ssh.custom(
        None,
        viewport(),
        &mut SemanticRoot {
            label: "CenteralSSH",
        },
    );
    assert_eq!(ssh.root_label(), "CenteralSSH");
}

#[test]
fn root_marker_does_not_infer_titles_text_or_button_names() {
    let mut walk = Walk::new(viewport());
    let mut unopted_title = "fixture account title".to_owned();
    walk.custom(None, viewport(), &mut unopted_title);
    let description = description();
    walk.custom(None, description.bounds, &mut control(&description));
    assert_eq!(walk.root_label(), GENERIC_ROOT_LABEL);
    assert_eq!(walk.descriptions.len(), 1);
    assert_eq!(root_node(walk.root_label()).label(), Some("Application"));
}

#[test]
fn ambiguous_empty_or_removed_root_marker_falls_back_without_reusing_old_label() {
    for labels in [
        vec![""],
        vec!["  "],
        vec!["Centeral", "Centeral"],
        vec!["Centeral", "CenteralSSH"],
    ] {
        let mut walk = Walk::new(viewport());
        for label in labels {
            walk.custom(None, viewport(), &mut SemanticRoot { label });
        }
        assert_eq!(walk.root_label(), GENERIC_ROOT_LABEL);
    }
    let mut first = Walk::new(viewport());
    first.custom(None, viewport(), &mut SemanticRoot { label: "Centeral" });
    let later = Walk::new(viewport());
    assert_ne!(first.root_label(), later.root_label());
    assert_eq!(later.root_label(), GENERIC_ROOT_LABEL);
}

fn field_description(value: FieldValue) -> Description {
    let mut description = description();
    description.kind = SemanticKind::Field {
        value,
        selection: None,
        read_only: false,
        required: true,
        invalid: false,
        has_editor: true,
    };
    description
}

fn field_control(description: &Description) -> SemanticField {
    let SemanticKind::Field {
        value,
        selection,
        read_only,
        required,
        invalid,
        ..
    } = &description.kind
    else {
        panic!("field fixture");
    };
    SemanticField {
        identity: description.key.0,
        occurrence: description.key.1,
        label: description.label.clone(),
        enabled: description.enabled,
        focused: description.focused,
        read_only: *read_only,
        required: *required,
        invalid: *invalid,
        value: value.clone(),
        selection: *selection,
        edit: Some(Box::new(|_, permit| permit.consume())),
    }
}

#[test]
fn explicit_field_segments_and_selection_use_editor_units_and_real_text_node() {
    let value = FieldValue::Text {
        value: "e\u{301}😀x".into(),
        character_lengths: Some(vec![3, 4, 1]),
    };
    let selection = Some(FieldSelection {
        anchor: 1,
        focus: 2,
    });
    assert!(valid_field(&value, selection));
    let mut description = field_description(value);
    if let SemanticKind::Field {
        selection: current, ..
    } = &mut description.kind
    {
        *current = selection;
    }
    let text_id = NodeId(77);
    let (node, text) = semantic_nodes(&description, text_id);
    assert_eq!(node.role(), Role::TextInput);
    assert_eq!(node.value(), Some("e\u{301}😀x"));
    assert_eq!(node.children(), &[text_id]);
    let text = text.expect("explicit normal text run");
    assert_eq!(text.role(), Role::TextRun);
    assert_eq!(text.character_lengths(), &[3, 4, 1]);
    let actual = node.text_selection().expect("actual explicit selection");
    assert_eq!(actual.anchor.node, text_id);
    assert_eq!(actual.anchor.character_index, 1);
    assert_eq!(actual.focus.character_index, 2);
    assert!(matches!(
        field_action(
            &description,
            Action::SetTextSelection,
            Some(&accesskit::ActionData::SetTextSelection(*actual)),
            text_id
        ),
        Some(FieldAction::SetSelection(FieldSelection {
            anchor: 1,
            focus: 2
        }))
    ));
}

#[test]
fn protected_field_exports_no_value_text_or_selection_but_keeps_editable_role() {
    let description = field_description(FieldValue::Protected);
    let (node, text) = semantic_nodes(&description, NodeId(88));
    assert_eq!(node.role(), Role::PasswordInput);
    assert!(
        node.value().is_none()
            && node.text_selection().is_none()
            && node.children().is_empty()
            && text.is_none()
    );
    assert!(node.supports_action(Action::SetValue));
    assert!(!node.supports_action(Action::SetTextSelection));
    let action = field_action(
        &description,
        Action::SetValue,
        Some(&accesskit::ActionData::Value("fixture-secret".into())),
        NodeId(88),
    )
    .expect("protected ordinary edit");
    assert_eq!(format!("{action:?}"), "FieldAction(..)");
    assert_eq!(format!("{:?}", FieldValue::Protected), "FieldValue(..)");
    assert!(!valid_field(
        &FieldValue::Protected,
        Some(FieldSelection {
            anchor: 0,
            focus: 0
        })
    ));
}

#[test]
fn field_payload_shape_size_segments_and_foreign_selection_are_rejected() {
    let value = FieldValue::Text {
        value: "é".into(),
        character_lengths: Some(vec![1, 1]),
    };
    assert!(!valid_field(&value, None));
    assert!(!valid_field(
        &FieldValue::Text {
            value: "x".into(),
            character_lengths: Some(vec![0, 1])
        },
        None
    ));
    assert!(!valid_field(
        &FieldValue::Text {
            value: "x".repeat(MAX_FIELD_BYTES + 1),
            character_lengths: Some(vec![1; MAX_FIELD_BYTES + 1])
        },
        None
    ));
    let mut request = ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: NodeId(1),
        data: Some(accesskit::ActionData::Value(
            "x".repeat(MAX_FIELD_BYTES + 1).into_boxed_str(),
        )),
    };
    assert!(!valid_request_shape(&request));
    request.data = Some(accesskit::ActionData::NumericValue(1.0));
    assert!(!valid_request_shape(&request));
    request.action = Action::Click;
    assert!(!valid_request_shape(&request));
    let description = field_description(FieldValue::Text {
        value: "x".into(),
        character_lengths: Some(vec![1]),
    });
    for (id, index) in [(NodeId(99), 0), (NodeId(2), 2)] {
        let data = accesskit::ActionData::SetTextSelection(accesskit::TextSelection {
            anchor: accesskit::TextPosition {
                node: id,
                character_index: index,
            },
            focus: accesskit::TextPosition {
                node: id,
                character_index: index,
            },
        });
        assert!(
            field_action(
                &description,
                Action::SetTextSelection,
                Some(&data),
                NodeId(2)
            )
            .is_none()
        );
    }
}

#[test]
fn actual_field_walk_delivers_bounded_edit_once_through_current_permit() {
    let protocol = Protocol::new();
    let description = field_description(FieldValue::Text {
        value: "old".into(),
        character_lengths: Some(vec![1, 1, 1]),
    });
    let records = records_for(&description);
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::SetValue,
        data: Some(accesskit::ActionData::Value("new".into())),
        text_node: records[&description.key].text_id,
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let sink = delivered.clone();
    let mut field = field_control(&description);
    field.edit = Some(Box::new(move |action, permit| {
        if !permit.consume() {
            return false;
        }
        if let FieldAction::SetValue(value) = action {
            sink.lock().unwrap().push(value);
            true
        } else {
            false
        }
    }));
    walk.custom(None, description.bounds, &mut field);
    walk.custom(None, description.bounds, &mut field);
    assert!(walk.invoked);
    assert_eq!(*delivered.lock().unwrap(), vec!["new".to_owned()]);
}

#[test]
fn disabled_readonly_and_replaced_field_do_not_edit() {
    let protocol = Protocol::new();
    let description = field_description(FieldValue::Text {
        value: "old".into(),
        character_lengths: Some(vec![1, 1, 1]),
    });
    let records = records_for(&description);
    let data = accesskit::ActionData::Value("new".into());
    let mut disabled = description.clone();
    disabled.enabled = false;
    assert!(field_action(&disabled, Action::SetValue, Some(&data), NodeId(1)).is_none());
    let mut readonly = description.clone();
    if let SemanticKind::Field { read_only, .. } = &mut readonly.kind {
        *read_only = true;
    }
    let (node, _) = semantic_nodes(&readonly, NodeId(1));
    assert!(node.is_read_only() && !node.supports_action(Action::SetValue));
    assert!(field_action(&readonly, Action::SetValue, Some(&data), NodeId(1)).is_none());
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::SetValue,
        data: Some(data),
        text_node: NodeId(1),
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    let mut replacement = field_control(&description);
    replacement.occurrence = OpaqueId::new();
    walk.custom(None, description.bounds, &mut replacement);
    assert!(!walk.invoked);
}

#[test]
fn field_value_and_privacy_change_revoke_queued_edit_admission() {
    let protocol = Protocol::new();
    let description = field_description(FieldValue::Text {
        value: "old".into(),
        character_lengths: Some(vec![1, 1, 1]),
    });
    let mut records = records_for(&description);
    let old_permit = protocol.permit(&records[&description.key]);
    let mut protected = description.clone();
    if let SemanticKind::Field { value, .. } = &mut protected.kind {
        *value = FieldValue::Protected;
    }
    reconcile_records(&mut records, &[protected]);
    reconcile_records(&mut records, std::slice::from_ref(&description));
    assert!(!old_permit.consume());
}

#[test]
fn explicit_control_roles_preserve_selection_toggle_and_expansion() {
    let original = description();
    let mut description = original.clone();
    for (role, expected) in [
        (ControlRole::Tab, Role::Tab),
        (ControlRole::RadioButton, Role::RadioButton),
        (ControlRole::CheckBox, Role::CheckBox),
        (ControlRole::Switch, Role::Switch),
    ] {
        description.kind = SemanticKind::Control {
            role,
            selected: Some(true),
            toggled: Some(false),
            expanded: Some(true),
        };
        let (node, text) = semantic_nodes(&description, NodeId(4));
        assert_eq!(node.role(), expected);
        assert_eq!(node.is_selected(), Some(true));
        assert_eq!(node.toggled(), Some(accesskit::Toggled::False));
        assert_eq!(node.is_expanded(), Some(true));
        assert!(text.is_none());
    }
    let mut walk = Walk::new(viewport());
    let mut role = SemanticRoleControl {
        control: control(&original),
        role: ControlRole::Tab,
        selected: Some(true),
        toggled: None,
        expanded: None,
    };
    walk.custom(None, original.bounds, &mut role);
    assert!(matches!(
        walk.descriptions[0].kind,
        SemanticKind::Control {
            role: ControlRole::Tab,
            selected: Some(true),
            ..
        }
    ));
}

#[test]
fn field_focus_uses_existing_id_and_final_deactivation_gate() {
    let mut protocol = Protocol::new();
    let description = field_description(FieldValue::Protected);
    let records = records_for(&description);
    let id = Id::new("explicit-field-focus");
    let mut walk = Walk::new(viewport());
    walk.dispatch = Some(Dispatch {
        description: description.clone(),
        action: Action::Focus,
        data: None,
        text_node: NodeId(0),
        document_ids: Vec::new(),
        permit: protocol.permit(&records[&description.key]),
    });
    walk.custom(
        Some(&id),
        description.bounds,
        &mut field_control(&description),
    );
    let (target, permit) = walk.focus.expect("field focus operation");
    protocol.handler.deactivate_accessibility();
    let mut called = false;
    assert!(!apply_current_focus(target, permit, |_| called = true));
    assert!(!called);
}

#[test]
fn unrepresentable_editor_unit_keeps_value_focus_and_edit_without_fake_selection() {
    let value = format!("a{}", "\u{301}".repeat(130));
    assert!(value.len() > usize::from(u8::MAX));
    let description = field_description(FieldValue::Text {
        value: value.clone(),
        character_lengths: None,
    });
    assert!(valid_field(
        &FieldValue::Text {
            value: value.clone(),
            character_lengths: None
        },
        None
    ));
    let (node, text) = semantic_nodes(&description, NodeId(9));
    assert_eq!(node.value(), Some(value.as_str()));
    assert!(node.supports_action(Action::Focus) && node.supports_action(Action::SetValue));
    assert!(!node.supports_action(Action::SetTextSelection));
    assert!(node.text_selection().is_none() && node.children().is_empty() && text.is_none());
}

#[test]
fn explicit_dialog_hierarchy_preserves_child_order_and_does_not_infer_text() {
    let mut walk = Walk::new(viewport());
    let dialog = OpaqueId::new();
    let region = OpaqueId::new();
    walk.custom(
        None,
        viewport(),
        &mut SemanticGroup {
            identity: dialog,
            role: GroupRole::Dialog,
            label: "Connect Request".into(),
        },
    );
    let mut first = description();
    first.key = (OpaqueId::new(), OpaqueId::new());
    walk.custom(None, first.bounds, &mut control(&first));
    walk.custom(
        None,
        viewport(),
        &mut SemanticGroup {
            identity: region,
            role: GroupRole::Group,
            label: "Actions".into(),
        },
    );
    let mut second = description();
    second.key = (OpaqueId::new(), OpaqueId::new());
    walk.custom(None, second.bounds, &mut control(&second));
    walk.custom(None, viewport(), &mut SemanticGroupEnd { identity: region });
    walk.custom(None, viewport(), &mut SemanticGroupEnd { identity: dialog });
    assert!(walk.groups_valid());
    let mut records = HashMap::new();
    reconcile_records(&mut records, &walk.descriptions);
    let group_ids = HashMap::from([(dialog, NodeId(800)), (region, NodeId(801))]);
    let children = hierarchy_children(&walk.descriptions, &walk.groups, &records, &group_ids);
    assert_eq!(children[&None], [NodeId(800)]);
    assert_eq!(
        children[&Some(dialog)],
        [records[&first.key].id, NodeId(801)]
    );
    assert_eq!(children[&Some(region)], [records[&second.key].id]);
    assert_eq!(group_role(walk.groups[0].role), Role::Dialog);
}

#[test]
fn malformed_or_duplicate_group_markers_fail_closed() {
    let id = OpaqueId::new();
    let mut unclosed = Walk::new(viewport());
    unclosed.custom(
        None,
        viewport(),
        &mut SemanticGroup {
            identity: id,
            role: GroupRole::Group,
            label: "Fixture".into(),
        },
    );
    assert!(!unclosed.groups_valid());
    unclosed.custom(
        None,
        viewport(),
        &mut SemanticGroupEnd {
            identity: OpaqueId::new(),
        },
    );
    assert!(!unclosed.groups_valid());
    let mut duplicate = Walk::new(viewport());
    for _ in 0..2 {
        duplicate.custom(
            None,
            viewport(),
            &mut SemanticGroup {
                identity: id,
                role: GroupRole::Group,
                label: "Fixture".into(),
            },
        );
        duplicate.custom(None, viewport(), &mut SemanticGroupEnd { identity: id });
    }
    assert!(!duplicate.groups_valid());
}

#[test]
fn moving_control_between_semantic_scopes_revokes_queued_admission() {
    let protocol = Protocol::new();
    let original = description();
    let mut records = records_for(&original);
    let permit = protocol.permit(&records[&original.key]);
    let mut moved = original.clone();
    moved.parent = Some(OpaqueId::new());
    reconcile_records(&mut records, &[moved]);
    assert!(!permit.consume());
}

#[test]
fn semantic_text_roles_expose_names_while_labels_use_their_text_value() {
    let mut description = description();
    description.label = "App integrations".into();
    for (role, expected_role, expected_name) in [
        (TextRole::Heading, Role::Heading, Some("App integrations")),
        (TextRole::Paragraph, Role::Paragraph, Some("App integrations")),
        (TextRole::Status, Role::Status, Some("App integrations")),
        (TextRole::Label, Role::Label, None),
    ] {
        description.kind = SemanticKind::Text {
            role,
            announce: false,
        };
        let (node, _) = semantic_nodes(&description, NodeId(4));
        assert_eq!(node.role(), expected_role);
        assert_eq!(node.label(), expected_name);
        assert_eq!(node.value(), Some("App integrations"));
    }
}

#[test]
fn explicit_normal_status_has_text_and_no_actions_or_implicit_descendant_harvest() {
    let mut walk = Walk::new(viewport());
    let mut plain = "unannotated text must not be harvested".to_owned();
    walk.custom(None, viewport(), &mut plain);
    assert!(walk.descriptions.is_empty());
    walk.custom(
        None,
        viewport(),
        &mut SemanticText {
            identity: OpaqueId::new(),
            occurrence: OpaqueId::new(),
            role: TextRole::Status,
            value: "Transfer paused".into(),
            announce: true,
        },
    );
    let description = &walk.descriptions[0];
    let (node, child) = semantic_nodes(description, NodeId(4));
    assert_eq!(node.role(), Role::Status);
    assert_eq!(node.value(), Some("Transfer paused"));
    assert_eq!(node.label(), Some("Transfer paused"));
    assert_eq!(node.live(), Some(accesskit::Live::Polite));
    assert!(!node.supports_action(Action::Click) && !node.supports_action(Action::SetValue));
    assert!(child.is_none());
}

// Private bridge child-module cases; prepared, not executed. No native adapter.
#[derive(Default)]
struct TestScroll {
    last_y: Option<f32>,
}
impl operation::Scrollable for TestScroll {
    fn snap_to(&mut self, _: operation::scrollable::RelativeOffset<Option<f32>>) {}
    fn scroll_to(&mut self, offset: operation::scrollable::AbsoluteOffset<Option<f32>>) {
        self.last_y = offset.y;
    }
    fn scroll_by(&mut self, _: operation::scrollable::AbsoluteOffset, _: Rectangle, _: Rectangle) {}
}
fn scroll_walk(description: &Description, dispatch: Option<Dispatch>) -> Walk {
    let mut walk = Walk::new(viewport());
    walk.dispatch = dispatch;
    let mut scroll = TestScroll::default();
    walk.scrollable(
        None,
        viewport(),
        Rectangle {
            height: 900.0,
            ..viewport()
        },
        Vector::ZERO,
        &mut scroll,
    );
    walk.traverse(&mut |op| {
        op.custom(
            Some(&Id::new("offscreen")),
            description.bounds,
            &mut control(description),
        );
    });
    walk
}
#[test]
fn offscreen_control_is_discoverable_but_cannot_click_until_revealed() {
    let mut source = description();
    source.bounds.y = 600.0;
    let observed = scroll_walk(&source, None).descriptions.remove(0);
    assert!(!observed.visible);
    assert_eq!(observed.bounds.y, 600.0);
    assert_eq!(observed.reveal, vec![(0, 436.0)]);
    let (node, _) = semantic_nodes(&observed, NodeId(0));
    assert!(node.supports_action(Action::Focus));
    assert!(!node.supports_action(Action::Click));
    let protocol = Protocol::new();
    let records = records_for(&observed);
    let permit = protocol.permit(&records[&observed.key]);
    let walk = scroll_walk(
        &source,
        Some(Dispatch {
            description: observed.clone(),
            action: Action::Click,
            data: None,
            text_node: NodeId(0),
            document_ids: Vec::new(),
            permit: permit.clone(),
        }),
    );
    assert!(!walk.invoked && walk.focus.is_none() && walk.reveal.is_none());
    assert!(permit.consume()); // rejected click did not consume or queue anything
}
#[test]
fn disabled_offscreen_row_can_reveal_without_focus_or_activation() {
    let mut source = description();
    source.bounds.y = 600.0;
    source.enabled = false;
    let observed = scroll_walk(&source, None).descriptions.remove(0);
    let protocol = Protocol::new();
    let records = records_for(&observed);
    let permit = protocol.permit(&records[&observed.key]);
    let walk = scroll_walk(
        &source,
        Some(Dispatch {
            description: observed,
            action: Action::ScrollIntoView,
            data: None,
            text_node: NodeId(0),
            document_ids: Vec::new(),
            permit,
        }),
    );
    assert!(!walk.invoked && walk.focus.is_none());
    let (moves, permit) = walk.reveal.expect("explicit reveal");
    assert!(permit.consume());
    let mut state = TestScroll::default();
    RevealScroll { moves, index: 0 }.scrollable(
        None,
        viewport(),
        viewport(),
        Vector::ZERO,
        &mut state,
    );
    assert_eq!(state.last_y, Some(436.0));
}
#[test]
fn offscreen_focus_uses_current_once_permit_and_reveal_keeps_node_identity() {
    let mut source = description();
    source.bounds.y = 600.0;
    let observed = scroll_walk(&source, None).descriptions.remove(0);
    let protocol = Protocol::new();
    let mut records = records_for(&observed);
    let native_id = records[&observed.key].id;
    let permit = protocol.permit(&records[&observed.key]);
    let walk = scroll_walk(
        &source,
        Some(Dispatch {
            description: observed.clone(),
            action: Action::Focus,
            data: None,
            text_node: NodeId(0),
            document_ids: Vec::new(),
            permit: permit.clone(),
        }),
    );
    let (id, current) = walk.focus.expect("current enabled target");
    assert_eq!(walk.focus_moves, vec![(0, 436.0)]);
    protocol.shared.active.store(false, Ordering::Release);
    assert!(!apply_current_focus(id, current, |_| panic!(
        "deactivated target must not focus"
    )));
    let mut shown = observed;
    shown.bounds.y = 164.0;
    shown.visible = true;
    shown.reveal.clear();
    reconcile_records(&mut records, &[shown]);
    assert_eq!(records[&source.key].id, native_id);
    assert!(!permit.consume());
}
#[test]
fn nested_form_reveal_matches_keyboard_inner_then_outer_and_clamps() {
    let outer = RevealFrame {
        index: 0,
        bounds: Rectangle {
            height: 100.0,
            ..viewport()
        },
        content: Rectangle {
            height: 1000.0,
            ..viewport()
        },
        translation: Vector::ZERO,
    };
    let inner = RevealFrame {
        index: 1,
        bounds: Rectangle {
            y: 100.0,
            height: 100.0,
            ..viewport()
        },
        content: Rectangle {
            height: 500.0,
            ..viewport()
        },
        translation: Vector::ZERO,
    };
    let moves = reveal_moves(
        Rectangle {
            y: 400.0,
            height: 20.0,
            ..viewport()
        },
        &[outer, inner],
    );
    assert_eq!(moves, vec![(1, 224.0), (0, 100.0)]);
}

// Actual Handler enqueue + current-record admission, without a native Adapter.
fn publish_test_records(protocol: &Protocol, records: &HashMap<(OpaqueId, OpaqueId), Record>) {
    *protocol.shared.node_leases.lock().unwrap() = records
        .values()
        .map(|record| (record.id, Arc::downgrade(&record.lease)))
        .collect();
}
fn enqueue_test_action(protocol: &mut Protocol, id: NodeId) -> BridgeEvent {
    protocol.handler.do_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: id,
        data: None,
    });
    protocol
        ._receiver
        .0
        .lock()
        .unwrap()
        .events
        .pop_front()
        .expect("actual Handler queued node lease")
}
#[test]
fn unrelated_status_update_preserves_queued_control_action_lease() {
    let mut protocol = Protocol::new();
    let stop = description();
    let mut status = description();
    status.kind = SemanticKind::Text {
        role: TextRole::Status,
        announce: false,
    };
    status.order = 1;
    status.label = "Frame rate 30".into();
    let mut records = HashMap::new();
    reconcile_records(&mut records, &[stop.clone(), status.clone()]);
    publish_test_records(&protocol, &records);
    let event = enqueue_test_action(&mut protocol, records[&stop.key].id);
    status.label = "Frame rate 31".into();
    reconcile_records(&mut records, &[stop.clone(), status]);
    publish_test_records(&protocol, &records);
    assert!(event_matches_record(&event, &records[&stop.key]));
    assert!(protocol.permit(&records[&stop.key]).consume());
}
#[test]
fn queued_control_lease_rejects_disable_reenable_and_modal_removal() {
    let mut protocol = Protocol::new();
    let stop = description();
    let mut records = records_for(&stop);
    publish_test_records(&protocol, &records);
    let event = enqueue_test_action(&mut protocol, records[&stop.key].id);
    let mut disabled = stop.clone();
    disabled.enabled = false;
    reconcile_records(&mut records, &[disabled]);
    reconcile_records(&mut records, std::slice::from_ref(&stop));
    assert!(!event_matches_record(&event, &records[&stop.key]));
    publish_test_records(&protocol, &records);
    let second = enqueue_test_action(&mut protocol, records[&stop.key].id);
    reconcile_records(&mut records, &[]);
    reconcile_records(&mut records, std::slice::from_ref(&stop));
    assert!(!event_matches_record(&second, &records[&stop.key]));
}
#[test]
fn queued_control_lease_rejects_changed_own_geometry_or_parent() {
    let mut protocol = Protocol::new();
    let stop = description();
    let mut records = records_for(&stop);
    publish_test_records(&protocol, &records);
    let event = enqueue_test_action(&mut protocol, records[&stop.key].id);
    let mut moved = stop.clone();
    moved.bounds.y += 10.0;
    reconcile_records(&mut records, std::slice::from_ref(&moved));
    assert!(!event_matches_record(&event, &records[&stop.key]));
    publish_test_records(&protocol, &records);
    let second = enqueue_test_action(&mut protocol, records[&stop.key].id);
    moved.parent = Some(OpaqueId::new());
    reconcile_records(&mut records, &[moved]);
    assert!(!event_matches_record(&second, &records[&stop.key]));
}

fn document_view() -> DocumentViewport {
    DocumentViewport {
        columns: 4,
        rows: 2,
        display_offset: 0,
        truncated: false,
        cursor: Some(DocumentPosition {
            row: 0,
            column: 3,
            side: DocumentSide::Left,
        }),
        lines: vec![
            DocumentLine {
                row: 0,
                cells: vec![
                    DocumentCell {
                        column: 0,
                        width: 1,
                        text: "a".into(),
                        selected: false,
                    },
                    DocumentCell {
                        column: 1,
                        width: 2,
                        text: "界".into(),
                        selected: false,
                    },
                    DocumentCell {
                        column: 3,
                        width: 1,
                        text: "e\u{301}".into(),
                        selected: false,
                    },
                ],
            },
            DocumentLine {
                row: 1,
                cells: vec![DocumentCell {
                    column: 0,
                    width: 1,
                    text: " ".into(),
                    selected: false,
                }],
            },
        ],
    }
}
fn document_description(viewport: DocumentViewport) -> Description {
    let mut description = description();
    description.label = "Remote terminal output".into();
    description.kind = SemanticKind::Document {
        viewport,
        announcements: false,
        has_handler: true,
    };
    description
}
#[test]
fn terminal_document_keeps_wide_combining_cells_and_exact_selection_units() {
    let view = document_view();
    assert!(valid_document(&view));
    let description = document_description(view.clone());
    let records = records_for(&description);
    let ids = &records[&description.key].document_ids;
    let (node, children) = document_nodes(&description, ids);
    assert_eq!(node.role(), Role::Terminal);
    assert_eq!(node.value(), Some("a界e\u{301}\n "));
    assert!(!node.supports_action(Action::SetValue));
    assert!(node.supports_action(Action::SetTextSelection));
    assert_eq!(children[0].1.character_lengths(), &[1, 3, 3]);
    let selected = accesskit::ActionData::SetTextSelection(accesskit::TextSelection {
        anchor: accesskit::TextPosition {
            node: ids[0],
            character_index: 1,
        },
        focus: accesskit::TextPosition {
            node: ids[0],
            character_index: 3,
        },
    });
    assert!(matches!(
        document_action(&view, ids, Action::SetTextSelection, Some(&selected)),
        Some(DocumentAction::Select {
            anchor: DocumentPosition {
                row: 0,
                column: 1,
                side: DocumentSide::Left
            },
            focus: DocumentPosition {
                row: 0,
                column: 3,
                side: DocumentSide::Right
            }
        })
    ));
    assert!(
        document_action(
            &view,
            ids,
            Action::SetValue,
            Some(&accesskit::ActionData::Value(
                "not a remote-input action".into()
            ))
        )
        .is_none()
    );
}
#[test]
fn terminal_document_rejects_forged_selection_and_marks_bounded_excerpt() {
    let mut view = document_view();
    view.columns = 500;
    assert!(!valid_document(&view));
    view.truncated = true;
    assert!(valid_document(&view));
    let description = document_description(view.clone());
    let records = records_for(&description);
    let ids = &records[&description.key].document_ids;
    let forged = accesskit::ActionData::SetTextSelection(accesskit::TextSelection {
        anchor: accesskit::TextPosition {
            node: NodeId(u64::MAX),
            character_index: 0,
        },
        focus: accesskit::TextPosition {
            node: ids[0],
            character_index: 1,
        },
    });
    assert!(document_action(&view, ids, Action::SetTextSelection, Some(&forged)).is_none());
    let (node, _) = document_nodes(&description, ids);
    assert!(node.label().unwrap().contains("excerpt"));
    view.lines[0].cells[0].text = "x".repeat(65536);
    assert!(!valid_document(&view));
}
#[test]
fn terminal_document_does_not_invent_linear_block_selection_or_log_text() {
    let mut view = document_view();
    view.lines[0].cells[0].selected = true;
    view.lines[0].cells[2].selected = true;
    let description = document_description(view.clone());
    let records = records_for(&description);
    let (node, _) = document_nodes(&description, &records[&description.key].document_ids);
    assert!(node.text_selection().is_none());
    assert!(!format!("{view:?}").contains('界'));
    assert!(matches!(
        document_action(
            &view,
            &records[&description.key].document_ids,
            Action::ScrollUp,
            None
        ),
        Some(DocumentAction::Scroll(3))
    ));
    assert!(matches!(
        document_action(
            &view,
            &records[&description.key].document_ids,
            Action::ScrollDown,
            None
        ),
        Some(DocumentAction::Scroll(-3))
    ));
}
#[test]
fn terminal_document_changed_output_revokes_queued_selection_permit() {
    let view = document_view();
    let description = document_description(view.clone());
    let protocol = Protocol::new();
    let mut records = records_for(&description);
    let permit = protocol.permit(&records[&description.key]);
    let mut changed = view;
    changed.lines[0].cells[0].text = "z".into();
    let mut next = description.clone();
    next.kind = SemanticKind::Document {
        viewport: changed,
        announcements: false,
        has_handler: true,
    };
    reconcile_records(&mut records, &[next]);
    assert!(!permit.consume());
}

#[test]
fn queued_action_cannot_acquire_new_epoch_across_deactivate_reactivate() {
    let mut protocol = Protocol::new();
    let target = description();
    let records = records_for(&target);
    publish_test_records(&protocol, &records);
    let started_epoch = protocol.shared.epoch.load(Ordering::Acquire);
    let mut other_handler = protocol.handler.clone();
    protocol.handler.enqueue_action(
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: records[&target.key].id,
            data: None,
        },
        || {
            other_handler.deactivate_accessibility();
            assert!(other_handler.request_initial_tree().is_some());
        },
    );
    let event = protocol
        ._receiver
        .0
        .lock()
        .unwrap()
        .events
        .pop_front()
        .expect("original request queued");
    assert_eq!(event.epoch, started_epoch);
    assert!(event_matches_record(&event, &records[&target.key]));
    assert!(!active_epoch(&protocol.shared, event.epoch));
    let fresh = enqueue_test_action(&mut protocol, records[&target.key].id);
    assert!(active_epoch(&protocol.shared, fresh.epoch));
    assert!(event_matches_record(&fresh, &records[&target.key]));
}

// Actual stock-widget regression in the existing private bridge harness.
include!("scroll_widget_tests.rs");
