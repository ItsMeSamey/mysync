//! Reducer/context checks only. These do not mint native authority or simulate a helper.
use super::*;
fn fixture() -> (AppState, DeviceDetailsBinding) {
    let mut app = super::super::tests::empty_state();
    app.screen = super::super::Screen::Dashboard;
    app.tab = super::super::Tab::Overview;
    app.public_key = "a".repeat(64);
    app.snapshot.local_public_key = app.public_key.clone();
    app.snapshot_loaded = true;
    app.snapshot
        .devices
        .push(centeral_sdk::protocol::DeviceRecord {
            id: "b".repeat(64),
            name: "Owned offline desktop".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
    let binding = super::super::device_details_binding(&app, &app.snapshot.devices[0]);
    super::super::device_inspection::enter(&mut app, binding.clone());
    (app, binding)
}
#[test]
fn stale_or_unavailable_device_actions_and_passive_ticks_cannot_start_work() {
    let (mut app, binding) = fixture();
    assert!(super::super::device_details_current(&app, &binding));
    let action = Message::Review(binding.clone(), app.device_mesh.sequence);
    let target = semantic_target(&action).unwrap();
    // A retained account snapshot without its original running Provider is not activation.
    assert!(resolve_semantic(&app, target.clone()).is_none());
    assert_eq!(update(&mut app, action).units(), 0);
    assert_eq!(update(&mut app, Message::Tick).units(), 0);
    assert!(is_quiescent(&app.device_mesh));
    app.device_mesh.sequence = 7;
    assert!(resolve_semantic(&app, target.clone()).is_none());
    app.feature_generation += 1;
    assert!(resolve_semantic(&app, target.clone()).is_none());
    app.public_key = "c".repeat(64);
    assert!(resolve_semantic(&app, target).is_none());
    assert!(app.device_mesh.controller.is_none());
    assert!(app.device_mesh.review.is_none());

    // Disclosure is presentation-only, including while an original task/poll is retained.
    let (mut app, binding) = fixture();
    app.device_mesh.pending = Some(0);
    app.device_mesh.poll_pending = Some(9);
    app.device_mesh.error = Some("Original error".into());
    let open = Message::ToggleSetup(binding.clone(), 0, 0, true);
    let stale_open = semantic_target(&open).unwrap();
    assert!(resolve_semantic(&app, stale_open.clone()).is_some());
    assert!(!open.is_close_completion());
    assert_eq!(
        update(&mut app, open).units(),
        1,
        "only the existing widget focus operation"
    );
    assert!(setup_expanded(&app.device_mesh, &binding));
    let close = Message::ToggleSetup(binding.clone(), 0, 1, false);
    assert_eq!(update(&mut app, close).units(), 1);
    assert!(
        resolve_semantic(&app, stale_open).is_none(),
        "open-close-old-open ABA is rejected"
    );
    assert_eq!(
        app.device_mesh.sequence, 0,
        "presentation never invalidates backend completions"
    );
    assert_eq!(app.device_mesh.pending, Some(0));
    assert_eq!(app.device_mesh.poll_pending, Some(9));
    assert_eq!(app.device_mesh.error.as_deref(), Some("Original error"));
    assert!(app.device_mesh.controller.is_none() && app.device_mesh.review.is_none());
    let reopen = Message::ToggleSetup(binding.clone(), 0, 2, true);
    let stale_reopen = semantic_target(&reopen).unwrap();
    let _ = update(&mut app, reopen);
    assert_eq!(update(&mut app, Message::Tick).units(), 0);
    assert!(
        setup_expanded(&app.device_mesh, &binding),
        "passive polling preserves expansion"
    );
    // Exercise real top-level modal transitions rather than changing/resetting the state directly.
    let _ = super::super::update(&mut app, AppMessage::CloseModal);
    assert!(app.modal.is_none());
    assert!(!setup_expanded(&app.device_mesh, &binding));
    let _ = super::super::update(
        &mut app,
        AppMessage::OpenModal(super::super::Modal::DeviceDetails(binding.clone())),
    );
    assert!(
        resolve_semantic(&app, stale_reopen).is_none(),
        "closed/reopened inspector rejects old actions"
    );
    let mut second = app.snapshot.devices[0].clone();
    second.id = "c".repeat(64);
    second.name = "Another inspected device".into();
    app.snapshot.devices.push(second);
    let other = super::super::device_details_binding(&app, &app.snapshot.devices[1]);
    let revision = app.device_mesh.setup_revision;
    let _ = update(
        &mut app,
        Message::ToggleSetup(binding.clone(), 0, revision, true),
    );
    let old_close = semantic_target(&Message::ToggleSetup(
        binding.clone(),
        0,
        revision + 1,
        false,
    ))
    .unwrap();
    let _ = super::super::update(&mut app, AppMessage::Resized(1280.0));
    let _ = super::super::update(
        &mut app,
        AppMessage::SwitchDeviceDetails {
            from: binding.clone(),
            to: other.clone(),
        },
    );
    assert_eq!(app.device_inspection, Some(other.clone()));
    assert!(
        !setup_expanded(&app.device_mesh, &binding) && !setup_expanded(&app.device_mesh, &other)
    );
    assert!(resolve_semantic(&app, old_close).is_none());
    app.logging_out = true;
    let blocked = Message::ToggleSetup(other, 0, app.device_mesh.setup_revision, true);
    assert_eq!(
        update(&mut app, blocked).units(),
        0,
        "logout rejects new display intents too"
    );
    assert_eq!(app.device_mesh.pending, Some(0));
    assert_eq!(app.device_mesh.poll_pending, Some(9));

    // A retained ordinary callback is also stale after collapse/reopen, even if
    // its backend sequence never changed and no native permit was involved.
    let (mut app, binding) = fixture();
    let open = setup_toggle(&app.device_mesh, &binding);
    let _ = update(&mut app, open);
    let edits = [
        Message::ToggleDevice(binding.clone(), 0, 1, binding.device_id.clone(), false),
        Message::ToggleIdentity(binding.clone(), 0, 1, binding.device_id.clone()),
        Message::ClearSelection(binding.clone(), 0, 1),
        Message::ToggleNames(binding.clone(), 0, 1, true),
    ];
    for edit in &edits {
        assert!(action_current(&app, edit));
    }
    let close = setup_toggle(&app.device_mesh, &binding);
    let _ = update(&mut app, close);
    for edit in &edits {
        assert!(!action_current(&app, edit));
    }
    let open = setup_toggle(&app.device_mesh, &binding);
    let _ = update(&mut app, open);
    for edit in edits {
        assert!(resolve_semantic(&app, semantic_target(&edit).unwrap()).is_none());
        assert_eq!(update(&mut app, edit).units(), 0);
    }
    assert_eq!(
        selected_devices(&app, &binding),
        vec![binding.device_id.clone()]
    );
    assert!(!app.device_mesh.names_draft && app.device_mesh.identity_details.is_empty());
    assert_eq!(app.device_mesh.sequence, 0);
    assert!(app.device_mesh.controller.is_none() && app.device_mesh.review.is_none());

    // The summary has a fixed display bound even for all 32 selected devices;
    // unavailable/unnamed entries keep their scope rather than borrowing a name.
    let (mut app, binding) = fixture();
    app.snapshot.devices = (0..32)
        .map(|index| centeral_sdk::protocol::DeviceRecord {
            id: format!("{index:064x}"),
            name: format!("Device {index} {}", "long name ".repeat(20)),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        })
        .collect();
    assert!(
        app.snapshot
            .devices
            .iter()
            .all(|device| device.name.len() <= 256)
    );
    let devices = app
        .snapshot
        .devices
        .iter()
        .map(|device| device.id.clone())
        .collect::<Vec<_>>();
    let summary = selection_summary(&app, &binding, &devices);
    assert!(summary.starts_with("Selected for connection (32): Device 0 "));
    assert!(summary.ends_with("; +30 more (open setup to view all)"));
    assert!(
        summary.chars().count() <= 140,
        "summary stays bounded independently of selected-name lengths"
    );
    app.snapshot.devices[0].name.clear();
    assert!(selection_summary(&app, &binding, &devices).contains("Unnamed device ("));
    app.snapshot.devices[0].revoked = true;
    assert!(selection_summary(&app, &binding, &devices).contains("Unavailable device ("));
    app.snapshot.local_public_key = "other account".into();
    let stale = selection_summary(&app, &binding, &devices);
    assert!(
        !stale.contains("Device 1"),
        "stale cached names cannot label this account's selection"
    );
    assert!(stale.starts_with("Selected for connection (32): Unavailable device ("));

    // Local selection edits mint no controller/review and remain useful offline.
    let (mut app, binding) = fixture();
    let open = setup_toggle(&app.device_mesh, &binding);
    let _ = update(&mut app, open);
    let mut second = app.snapshot.devices[0].clone();
    second.id = "c".repeat(64);
    second.name = "Second own device".into();
    app.snapshot.devices.push(second.clone());
    let select = Message::ToggleDevice(
        binding.clone(),
        0,
        app.device_mesh.setup_revision,
        second.id.clone(),
        true,
    );
    let queued = semantic_target(&select).unwrap();
    assert!(resolve_semantic(&app, queued.clone()).is_some());
    assert_eq!(update(&mut app, select).units(), 0);
    assert_eq!(
        selected_devices(&app, &binding),
        vec!["b".repeat(64), "c".repeat(64)]
    );
    assert!(app.device_mesh.controller.is_none() && app.device_mesh.review.is_none());
    assert!(
        resolve_semantic(&app, queued).is_none(),
        "selection sequence rejects queued replay"
    );
    let review = Message::ReviewSet(binding.clone(), app.device_mesh.sequence);
    assert!(
        resolve_semantic(&app, semantic_target(&review).unwrap()).is_none(),
        "offline selection is not review authority"
    );
    assert_eq!(update(&mut app, review).units(), 0);
    app.device_mesh.set_locked = true;
    let remove = Message::ToggleDevice(
        binding.clone(),
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
        second.id.clone(),
        false,
    );
    assert!(resolve_semantic(&app, semantic_target(&remove).unwrap()).is_none());
    assert_eq!(update(&mut app, remove).units(), 0);
    assert_eq!(
        app.device_mesh.selected_devices.len(),
        2,
        "retained set cannot be edited before joined Stop"
    );
    app.device_mesh.set_locked = false;
    app.snapshot.devices[1].revoked = true;
    assert!(
        !selection_current(&app, &binding),
        "revoked selected device invalidates the complete set"
    );
    app.snapshot.devices[1].revoked = false;
    app.snapshot.devices.push(second);
    assert!(
        !selection_current(&app, &binding),
        "duplicate exact identity is not selectable"
    );
    app.snapshot.devices.pop();
    app.snapshot.devices[1].revoked = true;
    let clear = Message::ClearSelection(
        binding.clone(),
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
    );
    assert!(
        resolve_semantic(&app, semantic_target(&clear).unwrap()).is_some(),
        "unavailable selected peer cannot trap an unstarted draft"
    );
    assert_eq!(update(&mut app, clear).units(), 0);
    assert!(
        selected_devices(&app, &binding).is_empty(),
        "clear is explicit; no reduced set is silently substituted"
    );
    assert!(app.device_mesh.controller.is_none() && app.device_mesh.review.is_none());
    app.snapshot.devices[1].revoked = false;
    app.device_mesh.selected_devices = vec!["b".repeat(64), "c".repeat(64)];
    app.device_mesh.set_locked = true;
    let clear = Message::ClearSelection(
        binding.clone(),
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
    );
    assert!(resolve_semantic(&app, semantic_target(&clear).unwrap()).is_none());
    assert_eq!(update(&mut app, clear).units(), 0);
    assert_eq!(
        app.device_mesh.selected_devices.len(),
        2,
        "clear cannot hide retained operations"
    );
    app.device_mesh.set_locked = false;
    let mut stale = binding.clone();
    stale.generation += 1;
    let edit = Message::ToggleDevice(
        stale,
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
        "c".repeat(64),
        false,
    );
    assert_eq!(update(&mut app, edit).units(), 0);
    assert_eq!(app.device_mesh.selected_devices.len(), 2);

    // Cleanup is bound to the original account/runtime epoch, independently of
    // admission to a selected peer. Losing that peer cannot strand the owner.
    let (mut app, binding) = fixture();
    app.device_mesh.context = Some((binding.account_id.clone(), binding.generation));
    app.snapshot.devices[0].revoked = true;
    assert!(!super::super::device_details_current(&app, &binding));
    assert!(cleanup_scope_current(
        &app,
        &binding.account_id,
        binding.generation
    ));
    app.snapshot.devices.clear();
    assert!(cleanup_scope_current(
        &app,
        &binding.account_id,
        binding.generation
    ));
    let cleanup = Message::StopOwned {
        account: binding.account_id.clone(),
        generation: binding.generation,
        sequence: app.device_mesh.sequence,
    };
    // Context alone is not authority: the real original controller is required.
    assert!(!cleanup_current(&app, &cleanup));
    assert_eq!(update(&mut app, cleanup).units(), 0);
    assert_eq!(
        update(&mut app, Message::Confirm(binding.clone(), 0)).units(),
        0
    );
    app.modal = None;
    assert!(cleanup_scope_current(
        &app,
        &binding.account_id,
        binding.generation
    ));
    app.feature_generation += 1;
    assert!(!cleanup_scope_current(
        &app,
        &binding.account_id,
        binding.generation
    ));
    app.feature_generation = binding.generation;
    app.public_key = "c".repeat(64);
    assert!(!cleanup_scope_current(
        &app,
        &binding.account_id,
        binding.generation
    ));
}
#[test]
fn retirement_keeps_the_original_pending_action_until_its_exact_completion() {
    let (mut app, _) = fixture();
    app.device_mesh.sequence = 7;
    app.device_mesh.pending = Some(7);
    app.device_mesh.poll_pending = Some(3);
    app.device_mesh.retiring = true;
    // Synthetic pending reducer state, no Provider/native owner is constructed.
    assert!(!is_quiescent(&app.device_mesh));
    assert_eq!(
        update(
            &mut app,
            Message::Finished(Box::new((6, Err("old result".into()))))
        )
        .units(),
        0
    );
    assert_eq!(app.device_mesh.pending, Some(7));
    assert!(!is_quiescent(&app.device_mesh));
    assert_eq!(
        update(
            &mut app,
            Message::Finished(Box::new((7, Err("cancelled original preparation".into()))))
        )
        .units(),
        0
    );
    assert!(app.device_mesh.pending.is_none());
    assert!(!is_quiescent(&app.device_mesh));
    assert_eq!(app.device_mesh.sequence, 7);
    assert_eq!(
        update(
            &mut app,
            Message::Polled(Box::new((2, 7, "b".repeat(64), Err("stale poll".into()))))
        )
        .units(),
        0
    );
    assert_eq!(app.device_mesh.poll_pending, Some(3));
    assert!(!is_quiescent(&app.device_mesh));
    assert_eq!(
        update(
            &mut app,
            Message::Polled(Box::new((
                3,
                7,
                "b".repeat(64),
                Err("original poll settled".into())
            )))
        )
        .units(),
        0
    );
    assert!(app.device_mesh.poll_pending.is_none());
    assert_eq!(app.device_mesh.sequence, 7);
    assert!(is_quiescent(&app.device_mesh));
    assert!(app.device_mesh.retiring);
    provider_started(&mut app.device_mesh);
    assert!(!app.device_mesh.retiring);
    assert!(app.device_mesh.controller.is_none());
    assert!(app.device_mesh.review.is_none());
    assert!(app.device_mesh.snapshot.is_none());
    assert_eq!(update(&mut app, Message::Tick).units(), 0);
}

#[test]
fn device_name_draft_is_passive_context_bound_and_never_a_copy_authority() {
    let (mut app, binding) = fixture();
    let open = setup_toggle(&app.device_mesh, &binding);
    let _ = update(&mut app, open);
    assert_eq!(
        name_choice(&app, &binding).unwrap(),
        NameChoice {
            requested: false,
            locked: false
        }
    );
    let enable = Message::ToggleNames(binding.clone(), 0, app.device_mesh.setup_revision, true);
    let queued = semantic_target(&enable).unwrap();
    assert!(resolve_semantic(&app, queued.clone()).is_some());
    assert_eq!(update(&mut app, enable).units(), 0);
    assert!(app.device_mesh.names_draft);
    assert!(app.device_mesh.controller.is_none() && app.device_mesh.review.is_none());
    assert!(
        resolve_semantic(&app, queued).is_none(),
        "old checkbox sequence cannot replay"
    );
    for _ in 0..3 {
        assert_eq!(update(&mut app, Message::Tick).units(), 0);
        assert!(
            name_choice(&app, &binding).unwrap().requested,
            "no-host polling preserves unsaved choice"
        );
    }
    assert_eq!(
        observed_name(&app, &binding).unwrap(),
        None,
        "requested is not configured"
    );
    let copy = Message::CopyName(
        binding.clone(),
        app.device_mesh.sequence,
        "not-a-working-hostname".into(),
    );
    assert!(resolve_semantic(&app, semantic_target(&copy).unwrap()).is_none());
    assert_eq!(update(&mut app, copy).units(), 0);
    let numeric = std::net::Ipv4Addr::new(100, 64, 0, 7);
    for sequence in [app.device_mesh.sequence, app.device_mesh.sequence - 1] {
        let copy = Message::CopyPeerAddress(binding.clone(), sequence, numeric);
        assert!(resolve_semantic(&app, semantic_target(&copy).unwrap()).is_none());
        assert_eq!(
            update(&mut app, copy).units(),
            0,
            "no clipboard authority for a stale or uninstalled peer"
        );
    }
    assert_eq!(
        choice_from_mode(true, Some(false)),
        NameChoice {
            requested: false,
            locked: true
        }
    );
    assert_eq!(
        choice_from_mode(false, Some(true)),
        NameChoice {
            requested: true,
            locked: true
        }
    );
    app.feature_generation += 1;
    assert_eq!(update(&mut app, Message::Tick).units(), 0);
    assert!(!app.device_mesh.names_draft && app.device_mesh.names_context.is_none());
    let stale = Message::ToggleNames(
        binding.clone(),
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
        true,
    );
    assert_eq!(update(&mut app, stale).units(), 0);
    assert!(!app.device_mesh.names_draft);
    app.feature_generation = binding.generation;
    let enable = Message::ToggleNames(
        binding.clone(),
        app.device_mesh.sequence,
        app.device_mesh.setup_revision,
        true,
    );
    assert_eq!(update(&mut app, enable).units(), 0);
    assert!(app.device_mesh.names_draft);
    app.public_key = "c".repeat(64);
    assert_eq!(update(&mut app, Message::Tick).units(), 0);
    assert!(!app.device_mesh.names_draft);
    assert!(app.device_mesh.controller.is_none());
}
