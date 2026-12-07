//! Focused actual-view and reducer-admission checks; prepared, NOT executed.
//! Native ActionPermit is deliberately not fabricated across crate boundaries.
use super::super::{self as app, Message, Screen, Tab};
use super::*;
use std::any::Any;

fn state() -> app::State {
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.public_key = "public-account-fixture".into();
    state.snapshot.local_public_key = state.public_key.clone();
    state.snapshot_loaded = true;
    state
}

#[test]
fn context_tracks_scope_and_owner_but_not_animation() {
    let mut state = state();
    let before = context(&state);
    state.page_transition = 0.25;
    state.navigation_highlights[0] = 0.5;
    assert!(before == context(&state));
    state.modal = Some(app::Modal::Connect);
    assert!(before != context(&state));
    state.modal = None;
    state.feature_generation += 1;
    assert!(before != context(&state));
}

#[test]
fn common_targets_resolve_to_ordinary_messages_and_reject_current_modal_or_close() {
    let mut state = state();
    assert!(matches!(
        Target::Navigate(Tab::Files).resolve(&state),
        Some(Message::TabChanged(Tab::Files))
    ));
    state.modal = Some(app::Modal::Connect);
    assert!(Target::Navigate(Tab::Files).resolve(&state).is_none());
    state.modal = None;
    state.closing_window = Some(iced::window::Id::unique());
    assert!(Target::Navigate(Tab::Files).resolve(&state).is_none());
}

#[test]
fn pending_policy_and_removed_rows_are_not_replayed() {
    let mut state = state();
    state.tab = Tab::Account;
    state.pending_operation = Some("Changing connection policy");
    assert!(
        Target::Policy(app::ConnectionPolicy::Open)
            .resolve(&state)
            .is_none()
    );
    state.pending_operation = None;
    assert!(matches!(
        Target::Policy(app::ConnectionPolicy::Open).resolve(&state),
        Some(Message::SetConnectionPolicy(_))
    ));
    assert!(
        Target::SelectApp("missing-app".into())
            .resolve(&state)
            .is_none()
    );
    assert!(Target::from_message(&Message::RestoreSeedChanged("secret fixture".into())).is_none());
    assert!(matches!(
        Target::from_message(&Message::RevealSecret),
        Some(Target::Dialog(DialogAction::Reveal))
    ));
    assert!(
        Target::Dialog(DialogAction::Reveal)
            .resolve(&state)
            .is_none()
    );
}

/// Observed role and its selected, toggled, and expanded states.
type ObservedControlRole = (ControlRole, Option<bool>, Option<bool>, Option<bool>);

#[derive(Default)]
struct Probe {
    roots: Vec<&'static str>,
    groups: Vec<(iced_winit::accessibility::GroupRole, String)>,
    roles: Vec<ObservedControlRole>,
    controls: Vec<(String, bool, bool, OpaqueId, OpaqueId)>,
    fields: Vec<(String, bool, bool)>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(group) = state.downcast_ref::<iced_winit::accessibility::SemanticGroup>() {
            self.groups.push((group.role, group.label.clone()));
        }
        if let Some(field) = state.downcast_ref::<iced_winit::accessibility::SemanticField>() {
            self.fields
                .push((field.label.clone(), field.enabled, field.edit.is_some()));
        }
        if let Some(root) = state.downcast_ref::<SemanticRoot>() {
            self.roots.push(root.label);
        }
        if let Some(value) = state.downcast_ref::<SemanticRoleControl>() {
            self.roles
                .push((value.role, value.selected, value.toggled, value.expanded));
        }
        let control = state
            .downcast_ref::<SemanticRoleControl>()
            .map(|value| &value.control)
            .or_else(|| state.downcast_ref::<SemanticControl>());
        if let Some(control) = control {
            self.controls.push((
                control.label.clone(),
                control.enabled,
                control.activate.is_some(),
                control.identity,
                control.occurrence,
            ));
        }
    }
}

fn inspect(state: &app::State, size: Size, renderer: &mut Renderer) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        app::view(state),
        size,
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    probe
}

#[test]
fn actual_main_tree_names_navigation_and_keeps_modal_background_inert() {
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
    let mut state = state();
    let wide = inspect(&state, Size::new(1100.0, 800.0), &mut renderer);
    assert_eq!(wide.roots, ["Centeral"]);
    assert!(
        wide.roles
            .iter()
            .any(|role| matches!(role, (ControlRole::Tab, Some(true), None, None)))
    );
    for name in ["Devices", "Files", "Network", "People", "Apps", "Settings"] {
        assert!(
            wide.controls
                .iter()
                .any(|row| row.0 == name && row.1 && row.2),
            "missing {name}"
        );
    }
    for hidden in ["Home", "SSH", "Desktops", "Tunnels", "Account"] {
        assert!(
            !wide.controls.iter().any(|row| row.0 == hidden),
            "obsolete navigation {hidden}"
        );
    }
    let ids: std::collections::HashSet<_> = wide.controls.iter().map(|row| row.3).collect();
    assert_eq!(
        ids.len(),
        wide.controls.len(),
        "distinct controls must not share a native identity"
    );
    let compact = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
    assert!(compact.controls.iter().any(|row| row.0 == "Menu"));
    assert!(
        compact
            .roles
            .iter()
            .any(|role| matches!(role, (ControlRole::Button, None, None, Some(false))))
    );
    state.tab = Tab::Account;
    let account = inspect(&state, Size::new(1100.0, 800.0), &mut renderer);
    assert!(
        account
            .roles
            .iter()
            .any(|role| matches!(role, (ControlRole::RadioButton, None, Some(true), None)))
    );
    state.modal = Some(app::Modal::Connect);
    let modal = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
    assert_eq!(modal.roots, ["Centeral"]);
    assert!(
        !modal
            .controls
            .iter()
            .any(|row| row.0 == "Devices" || row.0 == "Menu")
    );
    // This Connect check covers background exclusion. Browser field scope is
    // checked below; neither check establishes native accessibility acceptance.

    state.tab = Tab::Overview;
    state.modal = None;
    state
        .snapshot
        .devices
        .push(centeral_sdk::protocol::DeviceRecord {
            id: "b".repeat(64),
            name: "Studio workstation".into(),
            platform: "Linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: true,
            revoked: false,
        });
    let binding = app::device_details_binding(&state, &state.snapshot.devices[0]);
    drop(app::update(
        &mut state,
        Message::OpenModal(app::Modal::DeviceDetails(binding.clone())),
    ));
    let unknown = inspect(&state, Size::new(1280.0, 720.0), &mut renderer);
    assert!(
        unknown
            .groups
            .iter()
            .filter(|(_, label)| label == "Device details")
            .collect::<Vec<_>>()
            == [&(
                iced_winit::accessibility::GroupRole::Dialog,
                "Device details".to_owned()
            )],
        "unknown has exactly one Device details group with role Dialog"
    );
    assert!(
        !unknown
            .controls
            .iter()
            .any(|row| row.0 == "Devices" || row.0 == "Menu")
    );
    assert!(
        !unknown
            .fields
            .iter()
            .any(|field| field.0 == "Search devices")
    );
    drop(app::update(&mut state, Message::Resized(1280.0)));
    let browser = inspect(&state, Size::new(1280.0, 720.0), &mut renderer);
    assert!(
        browser
            .groups
            .iter()
            .filter(|(_, label)| label == "Device details")
            .collect::<Vec<_>>()
            == [&(
                iced_winit::accessibility::GroupRole::Region,
                "Device details".to_owned()
            )],
        "browser has exactly one Device details group with role Region"
    );
    assert_eq!(
        browser
            .fields
            .iter()
            .filter(|field| field.0 == "Search devices")
            .collect::<Vec<_>>(),
        [&("Search devices".to_owned(), true, true)],
        "only the active wide search publishes an editable field"
    );
    for name in [
        "Devices",
        "Settings",
        "Manage access",
        "Open files",
        "Open network services",
    ] {
        assert_eq!(
            browser
                .controls
                .iter()
                .filter(|row| row.0 == name && row.1 && row.2)
                .count(),
            1,
            "wide inspection keeps one active global control: {name}"
        );
    }
    assert!(state.modal.is_none() && state.device_inspection.as_ref() == Some(&binding));
    let wide_epoch = state.accessibility.epoch;
    let query = state.device_search.clone();
    drop(app::update(&mut state, Message::Resized(520.0)));
    let compact_browser = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
    assert!(
        compact_browser
            .groups
            .iter()
            .filter(|(_, label)| label == "Device details")
            .collect::<Vec<_>>()
            == [&(
                iced_winit::accessibility::GroupRole::Dialog,
                "Device details".to_owned()
            )],
        "compact_browser has exactly one Device details group with role Dialog"
    );
    assert!(
        !compact_browser
            .fields
            .iter()
            .any(|field| field.0 == "Search devices"),
        "neither the removed list nor the inert background publishes a compact search occurrence"
    );
    assert_eq!(
        state.device_inspection,
        Some(binding.clone()),
        "resize recovery retains the selected device binding"
    );
    // Resolution checks routing authority; accept additionally checks this epoch
    // and consumes a live native permit. Do not fabricate that permit here.
    assert!(
        Target::SetFieldValue(fields::FieldId::DeviceSearch, "replacement".into())
            .resolve(&state)
            .is_none()
    );
    let consumed = std::cell::Cell::new(0);
    assert!(!state.accessibility.admit(wide_epoch, || {
        consumed.set(consumed.get() + 1);
        true
    }));
    assert_eq!(
        consumed.get(),
        0,
        "a queued wide edit fails before native permit consumption"
    );
    assert_eq!(state.device_search, query);
    let compact_epoch = state.accessibility.epoch;
    drop(app::update(&mut state, Message::Resized(1280.0)));
    let reopened = inspect(&state, Size::new(1280.0, 720.0), &mut renderer);
    assert_eq!(
        reopened
            .fields
            .iter()
            .filter(|field| field.0 == "Search devices")
            .count(),
        1
    );
    for epoch in [wide_epoch, compact_epoch] {
        assert!(
            !state.accessibility.admit(epoch, || {
                consumed.set(consumed.get() + 1);
                true
            }),
            "restoring wide layout must not revive an earlier field request"
        );
    }
    assert_eq!(consumed.get(), 0);
    assert_eq!(state.device_search, query);
    assert_eq!(state.device_inspection, Some(binding.clone()));
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    {
        use app::device_mesh_app;
        drop(app::update(&mut state, Message::Resized(520.0)));
        state.snapshot.devices[0].current = false;
        let open = device_mesh_app::setup_toggle(&state.device_mesh, &binding);
        drop(app::update(&mut state, Message::DeviceMesh(open)));
        let expanded = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
        assert!(
            expanded
                .controls
                .iter()
                .any(|row| row.0 == "Use device names on this computer" && row.1 && row.2)
        );
        assert_eq!(
            expanded
                .controls
                .iter()
                .filter(|row| row.0 == "Review selected devices (1)" && !row.1 && !row.2)
                .count(),
            1,
            "expanded setup exposes its exact review scope without native admission"
        );
        let expanded_epoch = state.accessibility.epoch;
        let close = device_mesh_app::setup_toggle(&state.device_mesh, &binding);
        let device_mesh_app::Message::ToggleSetup(_, sequence, _, _) = &close else {
            panic!("the ordinary setup control must retain its current sequence");
        };
        let sequence = *sequence;
        drop(app::update(&mut state, Message::DeviceMesh(close)));
        // Assert the original epoch is revoked before publishing a replacement tree.
        assert!(!state.accessibility.admit(expanded_epoch, || panic!(
            "old editor permit consumed after collapse"
        )));
        let collapsed = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
        assert!(
            !collapsed
                .controls
                .iter()
                .any(|row| row.0 == "Use device names on this computer"
                    || row.0 == "Clear selection")
        );
        // The collapsed, unowned singleton keeps setup and disabled status
        // refresh; unavailable Review is shown only inside expanded setup.
        assert!(!collapsed.controls.iter().any(
            |row| row.0 == "Review connection" || row.0.starts_with("Review selected devices")
        ));
        assert_eq!(
            collapsed
                .controls
                .iter()
                .filter(|row| row.0 == "Edit connection setup" && row.1 && row.2)
                .count(),
            1
        );
        assert_eq!(
            collapsed
                .controls
                .iter()
                .filter(|row| row.0 == "Refresh IP networking status" && !row.1 && !row.2)
                .count(),
            1
        );
        // Use the real control's current sequence so rejection cannot be
        // explained by a stale message instead of the missing runtime owner.
        let review = Message::DeviceMesh(device_mesh_app::Message::ReviewSet(
            binding.clone(),
            sequence,
        ));
        assert!(
            Target::from_message(&review)
                .unwrap()
                .resolve(&state)
                .is_none()
        );
        assert_eq!(app::update(&mut state, review).units(), 0);
        assert!(device_mesh_app::is_quiescent(&state.device_mesh));
        let collapsed_epoch = state.accessibility.epoch;
        let open = device_mesh_app::setup_toggle(&state.device_mesh, &binding);
        drop(app::update(&mut state, Message::DeviceMesh(open)));
        for epoch in [expanded_epoch, collapsed_epoch] {
            assert!(!state.accessibility.admit(epoch, || panic!(
                "earlier editor permit revived after reopen"
            )));
        }
        let reopened = inspect(&state, Size::new(520.0, 480.0), &mut renderer);
        assert!(
            reopened
                .controls
                .iter()
                .any(|row| row.0 == "Use device names on this computer" && row.1 && row.2)
        );
        assert_eq!(
            reopened
                .controls
                .iter()
                .filter(|row| row.0 == "Review selected devices (1)" && !row.1 && !row.2)
                .count(),
            1,
            "reopening restores the same disabled review scope"
        );
        assert_eq!(state.device_inspection.as_ref(), Some(&binding));
        assert!(device_mesh_app::is_quiescent(&state.device_mesh));
        assert!(state.service_runtime.is_none() && state.swarm.is_none());
    }
}

#[test]
fn actual_common_list_exports_explicit_normal_label_not_routing_id() {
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
    let mut state = state();
    state.tab = Tab::Apps;
    state.snapshot.apps.push(centeral_sdk::protocol::AppRecord {
        id: "fixture.notes".into(),
        display_name: "Fixture Notes".into(),
        protocols: Vec::new(),
    });
    let probe = inspect(&state, Size::new(1100.0, 800.0), &mut renderer);
    assert!(
        probe
            .controls
            .iter()
            .any(|row| row.0.starts_with("Fixture Notes.") && row.1 && row.2)
    );
    assert!(
        !probe
            .controls
            .iter()
            .any(|row| row.0.starts_with("centeral-control-"))
    );
}

#[test]
fn actual_reducer_scope_aba_revokes_app_epoch_before_permit_consumption() {
    let mut state = state();
    let queued_epoch = state.accessibility.epoch;
    // These are real ordinary reducer transitions, not direct test mutation of
    // the semantic epoch. No task is polled and no provider/native work starts.
    drop(app::update(
        &mut state,
        Message::OpenModal(app::Modal::Connect),
    ));
    assert!(state.modal.is_some());
    drop(app::update(&mut state, Message::CloseModal));
    assert!(state.modal.is_none());
    let consumed = std::cell::Cell::new(0);
    assert!(!state.accessibility.admit(queued_epoch, || {
        consumed.set(consumed.get() + 1);
        true
    }));
    assert_eq!(
        consumed.get(),
        0,
        "old app epoch must fail before native permit consumption"
    );
    assert!(state.accessibility.admit(state.accessibility.epoch, || {
        consumed.set(consumed.get() + 1);
        true
    }));
    assert_eq!(consumed.get(), 1);
    // Native once-only admission remains exercised by the real private bridge
    // tests; this test deliberately does not fabricate an ActionPermit.
}

#[test]
fn real_subscription_registration_is_weak_and_unregisters_exact_receiver() {
    let owner = Accessibility::new();
    let identity = StreamIdentity {
        identity: owner.identity,
        broker: Arc::downgrade(&owner.broker),
    };
    let first = request_stream(&identity);
    let first_id = first.registration;
    assert!(
        owner
            .broker
            .current
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|value| value.identity == first_id)
    );
    let second = request_stream(&identity);
    let second_id = second.registration;
    drop(first);
    assert!(
        owner
            .broker
            .current
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|value| value.identity == second_id)
    );
    drop(second);
    assert!(owner.broker.current.lock().unwrap().is_none());
    let weak = Arc::downgrade(&owner.broker);
    drop(owner);
    assert!(
        weak.upgrade().is_none(),
        "no stream or callback may extend the app owner"
    );
}

#[test]
fn resolved_common_activation_uses_the_ordinary_navigation_reducer() {
    let mut state = state();
    let ordinary = Target::Navigate(Tab::Files)
        .resolve(&state)
        .expect("current explicit target");
    assert!(matches!(ordinary, Message::TabChanged(Tab::Files)));
    drop(app::update(&mut state, ordinary));
    assert_eq!(state.tab, Tab::Files);
    assert!(!state.navigation_open);
}

fn inspect_cached(
    state: &app::State,
    renderer: &mut Renderer,
    cache: iced_runtime::user_interface::Cache,
) -> (Probe, iced_runtime::user_interface::Cache) {
    let mut ui = iced_runtime::UserInterface::build(
        app::view(state),
        Size::new(1100.0, 800.0),
        cache,
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    (probe, ui.into_cache())
}

#[test]
fn ordinary_poll_and_identical_snapshot_preserve_reused_control_identity_and_admission() {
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
    let mut state = state();
    let epoch = state.accessibility.epoch;
    let (first, cache) = inspect_cached(
        &state,
        &mut renderer,
        iced_runtime::user_interface::Cache::default(),
    );
    let before_sequence = state.snapshot_sequence;
    drop(app::update(&mut state, Message::PeerPoll));
    assert!(
        state.snapshot_sequence != before_sequence,
        "exercise actual snapshot request path"
    );
    assert!(
        state.accessibility.epoch == epoch,
        "request bookkeeping cannot revoke controls"
    );
    let request = state
        .snapshot_request
        .clone()
        .expect("ordinary owned request");
    let unchanged = state.snapshot.clone();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(unchanged),
        },
    ));
    assert!(
        state.accessibility.epoch == epoch,
        "identical successful data cannot revoke controls"
    );
    let (later, _) = inspect_cached(&state, &mut renderer, cache);
    assert!(
        first.controls == later.controls,
        "real reused tree must preserve IDs and mount occurrences"
    );
    assert!(state.accessibility.admit(epoch, || true));
}

#[test]
fn ordinary_snapshot_removal_and_reappearance_revoke_target_epoch_before_next_render() {
    let mut state = state();
    state.snapshot.apps = vec![
        centeral_sdk::protocol::AppRecord {
            id: "kept".into(),
            display_name: "Kept".into(),
            protocols: Vec::new(),
        },
        centeral_sdk::protocol::AppRecord {
            id: "removed".into(),
            display_name: "Removed".into(),
            protocols: Vec::new(),
        },
    ];
    state.selected_app = Some("kept".into());
    let original = state.snapshot.clone();
    let before = state.accessibility.epoch;
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    let mut removed = original.clone();
    removed.apps.retain(|row| row.id != "removed");
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(removed),
        },
    ));
    assert!(state.accessibility.epoch != before);
    let missing_epoch = state.accessibility.epoch;
    assert!(
        Target::SelectApp("removed".into())
            .resolve(&state)
            .is_none()
    );
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(original),
        },
    ));
    assert!(state.accessibility.epoch != missing_epoch);
    assert!(
        !state
            .accessibility
            .admit(before, || panic!("stale permit must not be consumed"))
    );
    assert_eq!(state.selected_app.as_deref(), Some("kept"));
}

#[test]
fn actual_shared_group_occurrence_disappearance_revokes_before_reused_tree_frame() {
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
    let mut state = state();
    state.tab = Tab::People;
    let person = "ab".repeat(32);
    state.snapshot.people = vec![centeral_sdk::protocol::AccountRecord {
        public_key: person.clone(),
        display_name: Some("Person fixture".into()),
        status: app::ConnectionStatus::Connected,
        connected_at: Some(1),
    }];
    state.snapshot.groups = vec![centeral_sdk::protocol::GroupRecord {
        id: "shared-fixture".into(),
        name: "Shared fixture".into(),
        created_at: 1,
        resources: Vec::new(),
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: person.to_uppercase(),
            role: app::GroupRole::Admin,
        }],
    }];
    state.selected_social = Some(app::SocialSelection::Person(person.clone()));
    let original = state.snapshot.clone();
    let queued_epoch = state.accessibility.epoch;
    let (before, cache) = inspect_cached(
        &state,
        &mut renderer,
        iced_runtime::user_interface::Cache::default(),
    );
    assert_eq!(
        before
            .controls
            .iter()
            .filter(|row| row.0.starts_with("Shared fixture."))
            .count(),
        2,
        "main list and selected person's distinct shared-group occurrence"
    );
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    let mut removed = original.clone();
    removed.groups[0].members.clear();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(removed),
        },
    ));
    assert!(state.selected_social == Some(app::SocialSelection::Person(person.clone())));
    assert_eq!(state.snapshot.groups[0].id, "shared-fixture");
    assert_eq!(state.snapshot.people[0].public_key, person);
    // The same group remains a valid main-list action, but the previously queued
    // detail occurrence must fail before the old UI is rebuilt or permit used.
    assert!(matches!(
        Target::SelectSocial(app::SocialSelection::Group("shared-fixture".into())).resolve(&state),
        Some(Message::SelectSocial(_))
    ));
    assert!(!state.accessibility.admit(queued_epoch, || panic!(
        "removed occurrence cannot consume permit"
    )));
    let (after, cache) = inspect_cached(&state, &mut renderer, cache);
    assert_eq!(
        after
            .controls
            .iter()
            .filter(|row| row.0.starts_with("Shared fixture."))
            .count(),
        1
    );
    let absent_epoch = state.accessibility.epoch;
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(original),
        },
    ));
    assert!(state.accessibility.epoch != absent_epoch);
    assert!(!state.accessibility.admit(queued_epoch, || panic!(
        "membership ABA cannot revive old permit"
    )));
    let (restored, _) = inspect_cached(&state, &mut renderer, cache);
    assert_eq!(
        restored
            .controls
            .iter()
            .filter(|row| row.0.starts_with("Shared fixture."))
            .count(),
        2
    );
    for old in before
        .controls
        .iter()
        .filter(|row| row.0.starts_with("Shared fixture."))
    {
        assert!(
            !restored
                .controls
                .iter()
                .any(|row| row.3 == old.3 && row.4 == old.4)
        );
    }
}

#[test]
fn actual_search_filtered_rename_revokes_hidden_row_but_not_matching_rename() {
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
    let mut state = state();
    state.tab = Tab::Apps;
    state.app_search = "needle".into();
    state.snapshot.apps = vec![centeral_sdk::protocol::AppRecord {
        id: "fixture.editor".into(),
        display_name: "Needle editor".into(),
        protocols: Vec::new(),
    }];
    state.selected_app = Some("fixture.editor".into());
    let original = state.snapshot.clone();
    let queued_epoch = state.accessibility.epoch;
    let (before, cache) = inspect_cached(
        &state,
        &mut renderer,
        iced_runtime::user_interface::Cache::default(),
    );
    assert!(
        before
            .controls
            .iter()
            .any(|row| row.0.starts_with("Needle editor.") && row.1)
    );
    drop(app::update(&mut state, Message::PeerPoll));
    assert!(state.accessibility.epoch == queued_epoch);
    let request = state.snapshot_request.clone().unwrap();
    let mut hidden = original.clone();
    hidden.apps[0].display_name = "Different editor".into();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(hidden),
        },
    ));
    assert_eq!(state.selected_app.as_deref(), Some("fixture.editor"));
    assert_eq!(state.snapshot.apps[0].id, "fixture.editor");
    assert!(!state.accessibility.admit(queued_epoch, || panic!(
        "hidden filtered occurrence cannot consume permit"
    )));
    assert!(
        Target::SelectApp("fixture.editor".into())
            .resolve(&state)
            .is_none()
    );
    let (after, cache) = inspect_cached(&state, &mut renderer, cache);
    assert!(
        !after.controls.iter().any(
            |row| row.0.starts_with("Needle editor.") || row.0.starts_with("Different editor.")
        )
    );
    let absent_epoch = state.accessibility.epoch;
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(original),
        },
    ));
    assert!(state.accessibility.epoch != absent_epoch);
    assert!(!state.accessibility.admit(queued_epoch, || panic!(
        "filter ABA cannot revive old permit"
    )));
    let visible_epoch = state.accessibility.epoch;
    let (restored, cache) = inspect_cached(&state, &mut renderer, cache);
    assert!(
        restored
            .controls
            .iter()
            .any(|row| row.0.starts_with("Needle editor.") && row.1)
    );
    drop(app::update(&mut state, Message::PeerPoll));
    let request = state.snapshot_request.clone().unwrap();
    let mut matching = state.snapshot.clone();
    matching.apps[0].display_name = "Needle renamed".into();
    drop(app::update(
        &mut state,
        Message::SnapshotLoaded {
            request,
            result: Ok(matching),
        },
    ));
    assert!(
        state.accessibility.epoch == visible_epoch,
        "same actionable occurrence survives a matching rename/poll"
    );
    assert!(state.accessibility.admit(visible_epoch, || true));
    assert!(
        matches!(Target::SelectApp("fixture.editor".into()).resolve(&state),Some(Message::SelectApp(id))if id=="fixture.editor")
    );
    let (later, _) = inspect_cached(&state, &mut renderer, cache);
    assert!(
        later
            .controls
            .iter()
            .any(|row| row.0.starts_with("Needle renamed.") && row.1)
    );
}

#[test]
fn ordinary_resize_revokes_old_geometry_without_a_drawer_transition() {
    let mut state = state();
    state.navigation_open = false;
    let before = state.accessibility.epoch;
    drop(app::update(&mut state, Message::Resized(1100.0)));
    assert!(!state.navigation_open);
    assert!(
        !state
            .accessibility
            .admit(before, || panic!("old geometry cannot consume permit"))
    );
    let after = state.accessibility.epoch;
    // Payload contains no height: equal width is not proof of identical bounds.
    drop(app::update(&mut state, Message::Resized(1100.0)));
    assert!(state.accessibility.epoch != after);
    let resized = state.accessibility.epoch;
    drop(app::update(&mut state, Message::PeerPoll));
    assert!(
        state.accessibility.epoch == resized,
        "ordinary polling remains stable"
    );
}

#[test]
fn actual_composed_dialog_has_named_group_and_ordinary_primary_cancel_controls() {
    use iced_winit::accessibility::{GroupRole, SemanticGroup};
    #[derive(Default)]
    struct Groups(Vec<(GroupRole, String)>);
    impl Operation for Groups {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
            if let Some(group) = value.downcast_ref::<SemanticGroup>() {
                self.0.push((group.role, group.label.clone()));
            }
        }
    }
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
    let mut state = state();
    state.modal = Some(app::Modal::Connect);
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut groups = Groups::default();
    ui.operate(&renderer, &mut groups);
    assert!(
        groups
            .0
            .iter()
            .any(|(role, label)| *role == GroupRole::Dialog && !label.is_empty())
    );
    let mut controls = Probe::default();
    ui.operate(&renderer, &mut controls);
    assert!(
        controls
            .controls
            .iter()
            .any(|row| row.0 == "Send" && row.1 && row.2)
    );
    assert!(
        controls
            .controls
            .iter()
            .any(|row| row.0 == "Cancel" && row.1 && row.2)
    );
    assert!(
        !controls
            .controls
            .iter()
            .any(|row| row.0 == "Home" || row.0 == "Menu")
    );
}

#[test]
fn composed_dialog_admission_preserves_pending_close_but_rejects_lifecycle_actions() {
    let mut state = state();
    state.modal = Some(app::Modal::Connect);
    assert!(matches!(
        Target::Dialog(DialogAction::Connect).resolve(&state),
        Some(Message::ConnectAccount)
    ));
    state.pending_operation = Some("Sending connection request");
    assert!(
        Target::Dialog(DialogAction::Connect)
            .resolve(&state)
            .is_none()
    );
    assert!(matches!(
        Target::Dialog(DialogAction::Close).resolve(&state),
        Some(Message::CloseModal)
    ));
    state.pending_operation = None;
    state.logging_out = true;
    assert!(
        Target::Dialog(DialogAction::Connect)
            .resolve(&state)
            .is_none()
    );
    state.logging_out = false;
    state.modal = None;
    state.navigation_open = true;
    state.tab = Tab::People;
    assert!(
        Target::Dialog(DialogAction::Primary)
            .resolve(&state)
            .is_none()
    );
    state.navigation_open = false;
    state.tab = Tab::Files;
    assert!(
        Target::Dialog(DialogAction::Connect)
            .resolve(&state)
            .is_none()
    );
}

// Main SSH boundary checks. No native ActionPermit is manufactured.
#[test]
#[cfg(feature = "legacy-client-regressions")]
fn ssh_access_owner_uses_live_main_epoch_and_exact_ordinary_surface_gates() {
    let mut state = state();
    state.tab = Tab::Ssh;
    assert!(ssh_live(&state));
    let access = state.accessibility.ssh_access();
    assert!((access.live)(access.epoch));
    state.accessibility.invalidate();
    assert!(!(access.live)(access.epoch));
    let current = state.accessibility.ssh_access();
    assert!((current.live)(current.epoch));
    state.modal = Some(app::Modal::Connect);
    assert!(!ssh_live(&state));
    state.modal = None;
    state.navigation_open = true;
    assert!(!ssh_live(&state));
    state.navigation_open = false;
    state.tab = Tab::Files;
    assert!(!ssh_live(&state));
    state.tab = Tab::Ssh;
    state.logging_out = true;
    assert!(!ssh_live(&state));
    state.logging_out = false;
    state.closing_window = Some(iced::window::Id::unique());
    assert!(!ssh_live(&state));
    state.closing_window = None;
    state.screen = Screen::Welcome;
    assert!(!ssh_live(&state));
    state.screen = Screen::Dashboard;
    state.public_key.clear();
    assert!(!ssh_live(&state));
    drop(state);
    assert!(
        !(current.live)(current.epoch),
        "temporary terminal access cannot retain app owner"
    );
}

#[test]
#[cfg(feature = "legacy-client-regressions")]
fn ssh_targets_never_enter_generic_consuming_message_resolution() {
    let mut state = state();
    state.tab = Tab::Ssh;
    let target = Target::Ssh(app::features::ssh::ssh_access::Request {
        scope: app::features::ssh::ssh_access::scope(&state.ssh),
        action: app::features::ssh::ssh_access::Action::SetAnnouncements { paused: false },
    });
    assert!(
        target.resolve(&state).is_none(),
        "SSH must reach its explicit unconsumed-permit dispatch"
    );
}

// Add to existing app::semantics tests; actual widget operations, no native client.
#[derive(Default)]
struct FeedbackProbe {
    values: Vec<(iced_winit::accessibility::TextRole, String, bool)>,
}
impl Operation for FeedbackProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(text) = state.downcast_ref::<iced_winit::accessibility::SemanticText>() {
            self.values
                .push((text.role, text.value.clone(), text.announce));
        }
    }
}
#[test]
fn actual_dashboard_feedback_preserves_long_error_tail_and_does_not_harvest() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut state = state();
    let error = format!(
        "{} exact final recovery guidance",
        "ordinary visible failure ".repeat(120)
    );
    state.status = Some((error.clone(), false));
    state.snapshot_error = Some("refresh failed fixture".into());
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = FeedbackProbe::default();
    ui.operate(&renderer, &mut probe);
    assert!(probe.values.iter().any(|(role, value, announce)| matches!(
        role,
        iced_winit::accessibility::TextRole::Status
    ) && value == &error
        && *announce));
    assert!(
        probe
            .values
            .iter()
            .any(|(_, value, _)| value.contains("refresh failed fixture"))
    );
    // Explicit normal metadata/empty text helpers retain full actual values.
    let body = iced::widget::column![
        app::meta("Public identity", "public-fixture-id".into()),
        app::empty("No connected people yet.")
    ];
    let mut ui = iced_runtime::UserInterface::build(
        body,
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = FeedbackProbe::default();
    ui.operate(&renderer, &mut probe);
    assert!(
        probe
            .values
            .iter()
            .any(|(_, value, _)| value == "Public identity: public-fixture-id")
    );
    assert!(
        probe
            .values
            .iter()
            .any(|(_, value, _)| value == "No connected people yet.")
    );
}
#[test]
fn actual_modal_feedback_is_readable_while_background_and_protected_draft_stay_unexposed() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut state = state();
    state.status = Some(("covered background message".into(), false));
    state.modal = Some(app::Modal::RestoreAccount);
    state.restore_seed_input = "sensitive-test-draft".into();
    state.modal_error = Some("Restore validation failed: exact useful tail".into());
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = FeedbackProbe::default();
    ui.operate(&renderer, &mut probe);
    assert!(probe.values.iter().any(|(_, value, announce)| value
        == "Restore validation failed: exact useful tail"
        && *announce));
    assert!(
        !probe
            .values
            .iter()
            .any(|(_, value, _)| value.contains("sensitive-test-draft")
                || value.contains("covered background message"))
    );
}

#[test]
fn actual_welcome_keeps_creation_failure_and_pending_guidance_accessible() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Welcome;
    state.status = Some((
        "Create account failed: exact retry explanation".into(),
        false,
    ));
    state.pending_operation = Some("Opening account");
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = FeedbackProbe::default();
    ui.operate(&renderer, &mut probe);
    assert!(
        probe
            .values
            .iter()
            .any(|(_, value, _)| value == "Connect your apps, files, and devices privately.")
    );
    assert!(probe.values.iter().any(|(_, value, announce)| value
        == "Create account failed: exact retry explanation"
        && *announce));
    assert!(
        probe
            .values
            .iter()
            .any(|(_, value, announce)| value == "Opening account" && *announce)
    );
}
