// Included in the existing dashboard_status_tests module to reuse its actual
// Harness, CPU renderer, scrolling, focus probes and exclusive pixel capture.
// Display projections never construct a controller, opaque review, helper or route.
#[test]
fn device_mesh_review_and_cleanup_are_reachable_without_poll_focus_churn() {
    use super::super::device_mesh_app::{self, RenderProjection};
    fn fixture(projection: RenderProjection, size: Size) -> (State, DeviceDetailsBinding) {
        let mut state = unified_home_state(ThemeMode::Light);
        state.public_key = "a".repeat(64);
        state.snapshot.local_public_key = state.public_key.clone();
        state.snapshot_loaded = true;
        state.snapshot_error = None;
        state.feature_generation = 17;
        state.snapshot.devices = vec![DeviceRecord {
            id: "b".repeat(64),
            name: "Studio desktop".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        }];
        drop(update(&mut state, Message::Resized(size.width)));
        let binding = device_details_binding(&state, &state.snapshot.devices[0]);
        device_inspection::enter(&mut state, binding.clone());
        device_mesh_app::set_render_projection(&mut state, &binding, projection);
        (state, binding)
    }
    fn reach_text(
        harness: &mut Harness,
        state: &State,
        binding: &DeviceDetailsBinding,
        prefix: &str,
    ) {
        let probe = harness.inspect(state);
        let body_id = Id::from(format!(
            "management-modal-form:{:?}",
            Modal::DeviceDetails(binding.clone())
        ));
        let (_, viewport, content, _) = probe
            .scrolls
            .iter()
            .find(|entry| entry.0 == body_id)
            .unwrap();
        // The fixed dialog header may repeat a selected device's name. Resolve
        // only within this exact body's full content, including offscreen text;
        // horizontal containment and scroll reachability are asserted below.
        let candidates: Vec<_> = probe
            .texts
            .iter()
            .filter(|(text, bounds)| {
                text.starts_with(prefix)
                    && bounds.x >= content.x - 0.5
                    && bounds.x <= content.x + content.width + 0.5
                    && bounds.y >= content.y - 0.5
                    && bounds.y + bounds.height <= content.y + content.height + 0.5
            })
            .collect();
        assert_eq!(
            candidates.len(), 1,
            "device disclosure must identify one body text: {prefix}; candidates={candidates:?}; content={content:?}; viewport={viewport:?}"
        );
        let bounds = candidates[0].1;
        assert!(
            bounds.width > 0.0
                && bounds.x >= viewport.x - 0.5
                && bounds.x + bounds.width <= viewport.x + viewport.width - 8.0,
            "device disclosure must wrap before scrollbar: {bounds:?} {viewport:?}"
        );
        // Use ordinary existing scroll operations; long exact identities may need
        // scrolling, but both ends of the disclosure must be reachable.
        for (y, point) in [
            ((bounds.y - viewport.y).max(0.0), bounds.y),
            (
                (bounds.y + bounds.height - viewport.y - viewport.height).max(0.0),
                bounds.y + bounds.height,
            ),
        ] {
            harness.apply(
                state,
                iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        body_id.clone(),
                        scrollable::AbsoluteOffset {
                            x: Some(0.0),
                            y: Some(y),
                        },
                    ),
                ),
            );
            let after = harness.inspect(state);
            let (_, viewport, _, offset) = after
                .scrolls
                .iter()
                .find(|entry| entry.0 == body_id)
                .unwrap();
            let visible_point = point - offset.y;
            assert!(
                visible_point >= viewport.y - 1.0
                    && visible_point <= viewport.y + viewport.height + 1.0,
                "disclosure endpoint unreachable: {visible_point} {viewport:?}"
            );
        }
    }
    fn toggle_setup(harness: &mut Harness, state: &mut State, binding: &DeviceDetailsBinding, expanded: bool) {
        let id = format!("device-mesh:{}:{}:{}:setup", binding.account_id, binding.generation, binding.device_id);
        harness.focus(state, &id);
        let before = harness.inspect(state);
        let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(binding.clone())));
        let (_, viewport, _, offset) = before.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        let bounds = unified_control(&before, &id);
        unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport,
            "setup disclosure visible before key");
        let messages = harness.key(state, if expanded { key::Named::Enter } else { key::Named::Space });
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ToggleSetup(_, _, _, value))] if *value == expanded));
        for message in messages { harness.dispatch(state, message); }
        // No corrective focus/reveal after activation: inspect the returned operation's result.
        let after = harness.inspect(state);
        assert_eq!(after.focused, [Id::from(id.clone())]);
        let (_, viewport, _, offset) = after.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        let bounds = unified_control(&after, &id);
        unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport,
            "setup disclosure keeps focus and remains visible after key");
        assert_eq!(device_mesh_app::setup_expanded(&state.device_mesh, binding), expanded);
    }
    fn select_device(harness: &mut Harness, state: &mut State, binding: &DeviceDetailsBinding, id: &str, checked: bool) {
        let control = format!("device-mesh:{}:{}:{}:select:{id}", binding.account_id,
            binding.generation, binding.device_id);
        harness.focus(state, &control);
        let messages = harness.key(state, key::Named::Space);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ToggleDevice(target, _, _, device, value))]
            if target == binding && device == id && *value == checked));
        for message in messages { harness.dispatch(state, message); }
        assert_eq!(harness.inspect(state).focused, [Id::from(control)], "selection keeps its exact checkbox focus");
    }
    fn clear_selection(harness: &mut Harness, state: &mut State, binding: &DeviceDetailsBinding) {
        let control = format!("device-mesh:{}:{}:{}:clear-selection", binding.account_id,
            binding.generation, binding.device_id);
        harness.focus(state, &control);
        let messages = harness.key(state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ClearSelection(target, _, _))]
            if target == binding));
        for message in messages { harness.dispatch(state, message); }
    }
    fn disabled_action_bounds(harness: &mut Harness, state: &State, id: &str) -> Rectangle {
        use iced_winit::accessibility::{ControlRole, SemanticRoleControl};
        struct ActionProbe { id: Id, bounds: Vec<Rectangle> }
        impl Operation for ActionProbe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, value: &mut dyn std::any::Any) {
                if id == Some(&self.id)
                    && let Some(role) = value.downcast_ref::<SemanticRoleControl>() {
                    assert!(matches!(role.role, ControlRole::Button));
                    assert!(!role.control.enabled && role.control.activate.is_none(),
                        "the no-service fixture must not enable a connection action");
                    self.bounds.push(bounds);
                }
            }
        }
        let bounds = harness.with_ui(state, |ui, renderer| {
            let mut probe = ActionProbe { id: Id::from(id.to_owned()), bounds: Vec::new() };
            ui.operate(renderer, &mut probe);
            probe.bounds
        });
        assert_eq!(bounds.len(), 1, "one exact disabled semantic action: {id}");
        bounds[0]
    }
    let stopped = vec!["c".repeat(64), "d".repeat(64)];
    for size in [Size::new(520.0, 480.0), Size::new(1280.0, 720.0)] {
        let mut harness = Harness::with_bundled_font(size);
        let (mut selection_state, selection_binding) = fixture(RenderProjection::Authorization, size);
        let mut peer = selection_state.snapshot.devices[0].clone();
        peer.id = "e".repeat(64);
        peer.name = "Second laptop with a long descriptive name for compact device selection".into();
        selection_state.snapshot.devices.push(peer);
        harness.settle(&mut selection_state);
        assert!(!device_mesh_app::setup_expanded(&selection_state.device_mesh, &selection_binding));
        let initial = harness.inspect(&selection_state);
        assert!(!initial.texts.iter().any(|(label, _)| label.starts_with("Selected for connection (")));
        assert!(initial.texts.iter().any(|(label, _)| label == "Review connection"));
        assert!(!initial.texts.iter().any(|(label, _)| label == "Devices to connect together" || label == "Clear selection"));
        let review_id = format!("device-mesh:{}:{}:{}:review", selection_binding.account_id,
            selection_binding.generation, selection_binding.device_id);
        let review = disabled_action_bounds(&mut harness, &selection_state, &review_id);
        unified_label_in_control(&initial, "Review connection", review);
        reach_text(&mut harness, &selection_state, &selection_binding, "Review connection");
        // A review must retain explicit scope even for the inspected singleton.
        device_mesh_app::set_render_projection(&mut selection_state, &selection_binding,
            RenderProjection::SetReview(vec![selection_binding.device_id.clone()], Vec::new()));
        harness.settle(&mut selection_state);
        let reviewing = harness.inspect(&selection_state);
        assert!(reviewing.texts.iter().any(|(label, _)| label == "Selected for connection (1): Studio desktop"));
        assert!(!reviewing.texts.iter().any(|(label, _)| label == "Review connection"));
        reach_text(&mut harness, &selection_state, &selection_binding, "Devices to connect");
        reach_text(&mut harness, &selection_state, &selection_binding, &selection_binding.device_id);
        device_mesh_app::set_render_projection(&mut selection_state, &selection_binding, RenderProjection::Authorization);
        harness.settle(&mut selection_state);
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, true);
        let expanded = harness.inspect(&selection_state);
        assert!(expanded.texts.iter().any(|(label, _)| label == "Selected for connection (1): Studio desktop"));
        assert!(expanded.texts.iter().any(|(label, _)| label == "Review selected devices (1)"));
        // Ordinary selection controls establish empty and different-singleton scopes.
        clear_selection(&mut harness, &mut selection_state, &selection_binding);
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, false);
        let empty = harness.inspect(&selection_state);
        assert!(empty.texts.iter().any(|(label, _)| label == "Selected for connection (0): None"));
        let empty_review = disabled_action_bounds(&mut harness, &selection_state, &review_id);
        unified_label_in_control(&empty, "Review selected devices (0)", empty_review);
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, true);
        select_device(&mut harness, &mut selection_state, &selection_binding, &"e".repeat(64), true);
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, false);
        let other = harness.inspect(&selection_state);
        assert!(other.texts.iter().any(|(label, _)| label == "Selected for connection (1): Second laptop with a long descri…"));
        assert!(!other.texts.iter().any(|(label, _)| label == "Review connection"));
        let other_review = disabled_action_bounds(&mut harness, &selection_state, &review_id);
        unified_label_in_control(&other, "Review selected devices (1)", other_review);
        selection_state.snapshot.devices[1].revoked = true;
        harness.settle(&mut selection_state);
        let stale = harness.inspect(&selection_state);
        assert!(stale.texts.iter().any(|(label, _)| label.starts_with("Selected for connection (1): Unavailable device (")));
        assert!(!stale.texts.iter().any(|(label, _)| label == "Review connection"));
        let _ = disabled_action_bounds(&mut harness, &selection_state, &review_id);
        selection_state.snapshot.devices[1].revoked = false;
        harness.settle(&mut selection_state);
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, true);
        clear_selection(&mut harness, &mut selection_state, &selection_binding);
        select_device(&mut harness, &mut selection_state, &selection_binding, &selection_binding.device_id, true);
        let select_id = format!("device-mesh:{}:{}:{}:select:{}", selection_binding.account_id,
            selection_binding.generation, selection_binding.device_id, "e".repeat(64));
        harness.focus(&selection_state, &select_id);
        let messages = harness.key(&selection_state, key::Named::Space);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ToggleDevice(_, _, _, id, true))] if id == &"e".repeat(64)));
        for message in messages { harness.dispatch(&mut selection_state, message); }
        reach_text(&mut harness, &selection_state, &selection_binding, "Review selected devices (2)");
        assert!(selection_state.service_runtime.is_none(), "local selection is not an activation fixture");
        let identity_id = format!("device-mesh:{}:{}:{}:identity:{}", selection_binding.account_id,
            selection_binding.generation, selection_binding.device_id, "e".repeat(64));
        harness.focus(&selection_state, &identity_id);
        let messages = harness.key(&selection_state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ToggleIdentity(_, _, _, id))] if id == &"e".repeat(64)));
        for message in messages { harness.dispatch(&mut selection_state, message); }
        reach_text(&mut harness, &selection_state, &selection_binding, &"e".repeat(64));
        harness.focus(&selection_state, &identity_id);
        for message in harness.key(&selection_state, key::Named::Space) { harness.dispatch(&mut selection_state, message); }
        assert_eq!(harness.inspect(&selection_state).focused, [Id::from(identity_id)], "collapse preserves identity-control focus");
        assert!(!harness.inspect(&selection_state).texts.iter().any(|(text, _)| text == &"e".repeat(64)), "collapsed row retains no duplicate full identity text");
        let _ = files_render_capture(&mut harness, &selection_state, 1,
            &format!("device-mesh-device-selection-light-{}x{}.rgba", size.width as u32, size.height as u32));
        toggle_setup(&mut harness, &mut selection_state, &selection_binding, false);
        let collapsed = harness.inspect(&selection_state);
        assert!(collapsed.texts.iter().any(|(label, _)| label == "Selected for connection (2): Studio desktop, Second laptop with a long descri…"));
        assert!(collapsed.texts.iter().any(|(label, _)| label == "Review selected devices (2)"));
        assert!(!collapsed.texts.iter().any(|(label, _)| label == "Devices to connect together" || label == "Clear selection"));
        let appearance = if size.width > 520.0 { selection_state.theme_mode = ThemeMode::Dark; "dark" } else { "light" };
        let _ = files_render_capture(&mut harness, &selection_state, 1,
            &format!("device-mesh-collapsed-selection-{appearance}-{}x{}.rgba", size.width as u32, size.height as u32));
        // Check the complete normal action group using actual un-clipped layout,
        // after the existing immediate disclosure-focus oracle and capture.
        let action_id = |suffix: &str| format!("device-mesh:{}:{}:{}:{suffix}",
            selection_binding.account_id, selection_binding.generation, selection_binding.device_id);
        let before_actions = harness.inspect(&selection_state);
        let review = disabled_action_bounds(&mut harness, &selection_state, &action_id("review"));
        let refresh = disabled_action_bounds(&mut harness, &selection_state, &action_id("refresh"));
        let same_row = (review.y - refresh.y).abs() <= 0.5;
        if size.width > 520.0 {
            assert!(same_row, "wide normal actions should share a row: {review:?} {refresh:?}");
        }
        assert!(if same_row {
            refresh.x >= review.x + review.width + 7.5
        } else {
            refresh.y >= review.y + review.height + 7.5
        }, "normal actions must remain ordered and separated when wrapped: {review:?} {refresh:?}");
        let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(selection_binding.clone())));
        let (_, viewport, _, _) = before_actions.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        // Center the two actions together in content coordinates. Iced rounds
        // the painted scroll translation, so aligning the first edge can clip it.
        let group_top = review.y.min(refresh.y);
        let group_bottom = (review.y + review.height).max(refresh.y + refresh.height);
        let group_center = (group_top + group_bottom) / 2.0;
        let viewport_center = viewport.y + viewport.height / 2.0;
        let scroll_y = (group_center - viewport_center).max(0.0);
        harness.apply(&selection_state, iced::advanced::widget::operate(
            iced::advanced::widget::operation::scrollable::scroll_to(body_id.clone(),
                scrollable::AbsoluteOffset { x: Some(0.0), y: Some(scroll_y) })));
        let after_actions = harness.inspect(&selection_state);
        assert_eq!(after_actions.focused, before_actions.focused, "programmatic action-group scrolling does not replace focused identity");
        let (_, viewport, _, offset) = after_actions.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        for (suffix, label) in [("review", "Review selected devices (2)"), ("refresh", "Refresh IP networking status")] {
            let bounds = disabled_action_bounds(&mut harness, &selection_state, &action_id(suffix));
            assert!(bounds.height >= 32.0, "normal action target retains padding: {bounds:?}");
            unified_label_in_control(&after_actions, label, bounds);
            unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds },
                *viewport, "complete normal action remains reachable after wrapping");
        }
        let copy_id = format!("device-details:{}:{}:{:?}:{}:copy", selection_binding.account_id,
            selection_binding.generation, selection_binding.origin, selection_binding.device_id);
        unified_visible(unified_control(&after_actions, &copy_id), Rectangle::with_size(size),
            "normal action wrapping preserves the fixed footer");
        eprintln!("Normal action group before={review:?}/{refresh:?}; viewport={viewport:?}; offset={offset:?}; focus={:?}", after_actions.focused);
        selection_state.theme_mode = ThemeMode::Light;
        // Inspecting another device does not rewrite the account-wide selected set.
        let other = device_details_binding(&selection_state, &selection_state.snapshot.devices[1]);
        harness.dispatch(&mut selection_state, Message::SwitchDeviceDetails { from: selection_binding.clone(), to: other.clone() });
        let switched = harness.inspect(&selection_state);
        assert!(switched.texts.iter().any(|(label, _)| label.starts_with("Selected for connection (2): Studio desktop, ")));
        assert!(!device_mesh_app::setup_expanded(&selection_state.device_mesh, &other));
        harness.dispatch(&mut selection_state, Message::SwitchDeviceDetails { from: other, to: selection_binding.clone() });
        device_mesh_app::set_render_selection_locked(&mut selection_state.device_mesh, true);
        harness.settle(&mut selection_state);
        reach_text(&mut harness, &selection_state, &selection_binding, "Disconnect all devices before changing");
        device_mesh_app::set_render_projection(&mut selection_state, &selection_binding,
            RenderProjection::SetReview(vec!["b".repeat(64), "e".repeat(64)], stopped.clone()));
        harness.settle(&mut selection_state);
        for label in ["Devices to connect", "Connections that will close", "Studio desktop",
            "Second laptop with a long descriptive name for compact device selection"] {
            reach_text(&mut harness, &selection_state, &selection_binding, label);
        }
        for id in ["b".repeat(64), "e".repeat(64)] { reach_text(&mut harness, &selection_state, &selection_binding, &id); }
        let _ = files_render_capture(&mut harness, &selection_state, 1,
            &format!("device-mesh-selected-set-light-{}x{}.rgba", size.width as u32, size.height as u32));
        let (mut state, binding) = fixture(RenderProjection::Review(stopped.clone()), size);
        let mut affected = state.snapshot.devices[0].clone();
        affected.id = stopped[0].clone();
        affected.name = "Work laptop".into();
        state.snapshot.devices.push(affected.clone());
        assert_eq!(device_mesh_app::stopped_device_name(&state, &binding, &stopped[0]), Some("Work laptop"));
        assert_eq!(device_mesh_app::stopped_device_name(&state, &binding, &stopped[1]), None);
        state.snapshot.devices.push(affected);
        assert_eq!(device_mesh_app::stopped_device_name(&state, &binding, &stopped[0]), None,
            "ambiguous IDs must not acquire a display name");
        state.snapshot.devices.pop();
        state.snapshot.devices[1].name = " \n ".into();
        assert_eq!(device_mesh_app::stopped_device_name(&state, &binding, &stopped[0]), None);
        state.snapshot.devices[1].name = "Work laptop".into();
        state.snapshot.local_public_key = "old account".into();
        assert_eq!(device_mesh_app::stopped_device_name(&state, &binding, &stopped[0]), None,
            "another account's cached device names cannot label this review");
        state.snapshot.local_public_key = state.public_key.clone();
        let mut stale = binding.clone();
        stale.generation += 1;
        assert_eq!(device_mesh_app::stopped_device_name(&state, &stale, &stopped[0]), None);
        stale = binding.clone();
        stale.account_id = "another account".into();
        assert_eq!(device_mesh_app::stopped_device_name(&state, &stale, &stopped[0]), None);
        harness.settle(&mut state);
        reach_text(
            &mut harness,
            &state,
            &binding,
            "Changing the saved policy will stop ALL",
        );
        for label in ["Connections that will close", "Work laptop"] {
            reach_text(&mut harness, &state, &binding, label);
        }
        for device in &stopped {
            reach_text(&mut harness, &state, &binding, device);
            assert_eq!(harness.inspect(&state).texts.iter().filter(|(text, _)| text == device).count(), 1,
                "each exact affected identity appears once, including unknown-name fallback");
        }
        let probe = harness.inspect(&state);
        let body_id = Id::from(format!(
            "management-modal-form:{:?}",
            Modal::DeviceDetails(binding.clone())
        ));
        let (_, viewport, content, _) = probe
            .scrolls
            .iter()
            .find(|entry| entry.0 == body_id)
            .unwrap();
        // The wide sidebar repeats friendly names. Pair both exact labels in
        // this body's content, preserving the separate global identity check.
        let body_text = |label: &str| {
            let matches: Vec<_> = probe
                .texts
                .iter()
                .filter(|(text, bounds)| {
                    text == label
                        && bounds.x >= content.x - 0.5
                        && bounds.x <= content.x + content.width + 0.5
                        && bounds.y >= content.y - 0.5
                        && bounds.y + bounds.height <= content.y + content.height + 0.5
                })
                .collect();
            assert_eq!(matches.len(), 1,
                "exact body label must be unique: {label}; matches={matches:?}; content={content:?}; viewport={viewport:?}");
            matches[0].1
        };
        let named = body_text("Work laptop");
        let identity = body_text(&stopped[0]);
        assert!(identity.y >= named.y + named.height && identity.y <= named.y + named.height + 3.0,
            "the exact identity stays directly beneath its current friendly name: named={named:?}; identity={identity:?}; content={content:?}; viewport={viewport:?}");
        let cancel = format!(
            "device-mesh:{}:{}:{}:cancel",
            binding.account_id, binding.generation, binding.device_id
        );
        harness.focus(&state, &cancel);
        let focused = harness.inspect(&state).focused;
        assert_eq!(
            focused,
            [Id::from(cancel.clone())],
            "Cancel must actually own focus before the poll"
        );
        device_mesh_app::set_render_poll_pending(&mut state.device_mesh, true);
        assert!(harness.redraw(&state).is_empty());
        assert_eq!(
            harness.inspect(&state).focused,
            focused,
            "read-only status poll must not steal/disable focus"
        );
        device_mesh_app::set_render_poll_pending(&mut state.device_mesh, false);
        let close = format!(
            "centeral-control-36:{}",
            keyboard_target(Some(&Message::CloseModal))
        );
        unified_visible(
            unified_control(&harness.inspect(&state), &close),
            Rectangle::with_size(size),
            "Close remains fixed outside review scrolling",
        );
        let name = format!(
            "device-mesh-review-light-{}x{}.rgba",
            size.width as u32, size.height as u32
        );
        let _ = files_render_capture(&mut harness, &state, 1, &name);
        // Explicitly projected authorization/setup phase: no fabricated distinction
        // between a polkit dialog and setup, and no helper execution.
        device_mesh_app::set_render_projection(
            &mut state,
            &binding,
            RenderProjection::Authorization,
        );
        harness.settle(&mut state);
        reach_text(
            &mut harness,
            &state,
            &binding,
            "Waiting for authorization or setup",
        );

        if size.width == 520.0 {
            let missing_helper = concat!(
                "Centeral VPN helper is missing at /usr/libexec/centeral-vpn-helper. ",
                "Ask your system administrator to install the Centeral VPN helper component.",
            );
            let (mut failed, failed_binding) =
                fixture(RenderProjection::SetupFailure(missing_helper), size);
            harness.settle(&mut failed);
            reach_text(&mut harness, &failed, &failed_binding, missing_helper);
            let probe = harness.inspect(&failed);
            assert!(!probe.texts.iter().any(|(text, _)| {
                text == "Copy hostname" || text == "Copy address"
            }));
            harness.focus(&failed, &close);
            assert_eq!(harness.inspect(&failed).focused, [Id::from(close.clone())]);
            assert!(failed.service_runtime.is_none() && failed.swarm.is_none());
        }

        let (mut state, binding) = fixture(RenderProjection::Cleanup, size);
        let former_devices = std::mem::take(&mut state.snapshot.devices); // The original peer was removed.
        assert!(!device_details_current(&state, &binding));
        harness.settle(&mut state);
        reach_text(
            &mut harness,
            &state,
            &binding,
            "Authorization or setup did not complete",
        );
        let retry = "device-mesh-owned-cleanup";
        harness.focus(&state, retry);
        let probe = harness.inspect(&state);
        let body_id = Id::from(format!(
            "management-modal-form:{:?}",
            Modal::DeviceDetails(binding.clone())
        ));
        let (_, body, _, offset) = probe
            .scrolls
            .iter()
            .find(|entry| entry.0 == body_id)
            .unwrap();
        let bounds = unified_control(&probe, retry);
        unified_label_in_control(&probe, "Retry disconnecting all devices", bounds);
        unified_visible(
            Rectangle {
                x: bounds.x - offset.x,
                y: bounds.y - offset.y,
                ..bounds
            },
            *body,
            "cleanup retry reachable after selected peer removal",
        );
        unified_visible(
            unified_control(&probe, &close),
            Rectangle::with_size(size),
            "Close remains reachable during cleanup failure",
        );
        let messages = harness.key(&state, key::Named::Enter);
        assert!(
            matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::StopOwned { account, generation:17, .. })] if account == &binding.account_id)
        );
        let stale_retry = messages[0].clone();
        for message in messages {
            // A display projection gives no original controller authority. Preserve
            // the real typed guard rather than turning the fixture into a launcher.
            assert!(
                semantics::Target::from_message(&message)
                    .unwrap()
                    .resolve(&state)
                    .is_none()
            );
            assert_eq!(update(&mut state, message).units(), 0);
        }
        assert_eq!(device_inspection::active_binding(&state), Some(&binding),
            "an unavailable selected identity must keep its original cleanup inspector open");
        assert_eq!(harness.inspect(&state).focused, [Id::from(retry)],
            "rejected cleanup input must not move focus to the background search field");
        let name = format!(
            "device-mesh-cleanup-light-{}x{}.rgba",
            size.width as u32, size.height as u32
        );
        let _ = files_render_capture(&mut harness, &state, 1, &name);
        // A previous generation may retain an unavailable panel until Close.
        // Its old action and address filter must never admit a new mesh owner.
        state.snapshot.devices = former_devices;
        state.device_search = "100.64.0.7".into();
        state.feature_generation += 1;
        assert!(!device_details_identity_current(&state, &binding));
        assert!(device_inspection::active_binding(&state).is_none());
        assert!(semantics::Target::from_message(&stale_retry).unwrap().resolve(&state).is_none());
        assert_eq!(update(&mut state, stale_retry).units(), 0);
        assert_eq!(device_browser_binding(&state), Some(&binding));
        assert_eq!(state.device_search, "100.64.0.7");
        assert!(device_mesh_app::is_quiescent(&state.device_mesh));
        harness.focus(&state, &close);
        let messages = harness.key(&state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::CloseModal]));
        for message in messages {
            harness.dispatch(&mut state, message);
        }
        assert!(state.modal.is_none() && state.device_inspection.is_none());
        assert_eq!(state.device_search, "100.64.0.7");
        assert!(state.service_runtime.is_none() && state.swarm.is_none());
        // DNS presentation only: the fixture never constructs a native owner or working resolver.
        let (mut names_state, names_binding) = fixture(RenderProjection::Authorization, size);
        harness.settle(&mut names_state);
        toggle_setup(&mut harness, &mut names_state, &names_binding, true);
        let names_id = format!("device-mesh:{}:{}:{}:device-names", names_binding.account_id,
            names_binding.generation, names_binding.device_id);
        harness.focus(&names_state, &names_id);
        assert_eq!(harness.inspect(&names_state).focused, [Id::from(names_id.clone())]);
        let messages = harness.key(&names_state, key::Named::Space);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::ToggleNames(_, _, _, true))]));
        for message in messages { harness.dispatch(&mut names_state, message); }
        reach_text(&mut harness, &names_state, &names_binding, "Hostname unavailable until local DNS setup succeeds");
        harness.focus(&names_state, &names_id);
        device_mesh_app::set_render_poll_pending(&mut names_state.device_mesh, true);
        harness.settle(&mut names_state);
        assert_eq!(harness.inspect(&names_state).focused, [Id::from(names_id.clone())], "read-only poll preserves the DNS draft control focus");
        device_mesh_app::set_render_poll_pending(&mut names_state.device_mesh, false);
        device_mesh_app::set_render_projection(&mut names_state, &names_binding, RenderProjection::NativeNamesReview(true));
        harness.settle(&mut names_state);
        reach_text(&mut harness, &names_state, &names_binding, "Device names: requested for this computer.");
        reach_text(&mut harness, &names_state, &names_binding, "Enable local IP networking for this connection");
        reach_text(&mut harness, &names_state, &names_binding, "Authorize and set up");
        let _ = files_render_capture(&mut harness, &names_state, 1,
            &format!("device-mesh-dns-review-light-{}x{}.rgba", size.width as u32, size.height as u32));
        let hostname = format!("d-{}.a-{}.centeral.internal", "b".repeat(52), "a".repeat(52));
        let address = std::net::Ipv4Addr::new(100, 64, 0, 7);
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: Some(hostname.clone()), address: Some(address) });
        harness.settle(&mut names_state);
        reach_text(&mut harness, &names_state, &names_binding, "This setting belongs to the current IP connections.");
        reach_text(&mut harness, &names_state, &names_binding, &hostname);
        reach_text(&mut harness, &names_state, &names_binding, "Copy hostname");
        // A retained host choice is deliberately disabled and must not become a
        // keyboard target. The earlier editable draft and poll already proved focus.
        harness.apply(&names_state, keyboard::focus(names_id.clone()));
        assert!(!harness.inspect(&names_state).focused.contains(&Id::from(names_id.clone())),
            "a locked device-name choice must reject keyboard focus");
        // Unlike an editable focused control, this disabled target must ignore
        // both real Space events. Harness::key requires Captured for activation.
        let events = [
            iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(key::Named::Space),
                modified_key: keys::Key::Named(key::Named::Space),
                physical_key: key::Physical::Code(key::Code::Space),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
                text: None,
                repeat: false,
            }),
            iced::Event::Keyboard(keys::Event::KeyReleased {
                key: keys::Key::Named(key::Named::Space),
                modified_key: keys::Key::Named(key::Named::Space),
                physical_key: key::Physical::Code(key::Code::Space),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
            }),
        ];
        let (messages, statuses) = harness.event(&names_state, &events);
        assert_eq!(statuses, [iced::event::Status::Ignored; 2],
            "a locked unfocused device-name choice must ignore Space press and release");
        assert!(messages.is_empty(), "projected retained host choice is locked");
        let copy_hostname_id = format!("device-mesh:{}:{}:{}:copy-connection-hostname", names_binding.account_id,
            names_binding.generation, names_binding.device_id);
        harness.focus(&names_state, &copy_hostname_id);
        let messages = harness.key(&names_state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::CopyName(binding, _, value))]
            if binding == &names_binding && value == &hostname));
        for message in messages {
            assert_eq!(update(&mut names_state, message).units(), 0, "rendered hostname grants no clipboard/native authority");
        }
        let _ = files_render_capture(&mut harness, &names_state, 1,
            &format!("device-mesh-dns-hostname-light-{}x{}.rgba", size.width as u32, size.height as u32));
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: None, address: None });
        harness.settle(&mut names_state);
        reach_text(&mut harness, &names_state, &names_binding, "Hostname unavailable until local DNS setup succeeds");
        assert!(!harness.inspect(&names_state).texts.iter().any(|(text, _)| text == &hostname || text == "Copy hostname"));
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: Some(hostname.clone()), address: None });
        harness.settle(&mut names_state);
        assert!(!harness.inspect(&names_state).texts.iter().any(|(text, _)|
            text == &hostname || text == "Copy hostname" || text == "Copy IPv4 address"),
            "a retained hostname without an installed peer lease grants no address controls");
        let now = unix_millis();
        names_state.snapshot.devices[0].added_at = now.saturating_sub(300_000);
        names_state.snapshot.devices[0].last_seen_at = now;
        use centeral::service::DeviceMeshPhase;
        for (phase, label) in [
            (DeviceMeshPhase::NegotiatedNoNative, "Device connection negotiated. Local IP networking is not enabled"),
            (DeviceMeshPhase::CleanupPending, "Cleanup remains pending"),
        ] {
            device_mesh_app::set_render_projection(&mut names_state, &names_binding,
                RenderProjection::PeerAddress { phase, address });
            harness.settle(&mut names_state);
            let view = harness.inspect(&names_state);
            assert!(view.texts.iter().any(|(text, _)| text == label));
            assert!(!view.texts.iter().any(|(text, _)| matches!(text.as_str(),
                "Copy IPv4 address" | "IPv4 address" | "Copy hostname")));
        }
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::PeerAddress { phase: centeral::service::DeviceMeshPhase::LocalPeerInstalled, address });
        harness.settle(&mut names_state);
        reach_text(&mut harness, &names_state, &names_binding, "IPv4 address");
        reach_text(&mut harness, &names_state, &names_binding, &address.to_string());
        reach_text(&mut harness, &names_state, &names_binding, "Copy IPv4 address");
        assert!(!harness.inspect(&names_state).texts.iter().any(|(text, _)| text == "Copy hostname"));
        let copy_ipv4_id = format!("device-mesh:{}:{}:{}:copy-connection-address", names_binding.account_id,
            names_binding.generation, names_binding.device_id);
        harness.focus(&names_state, &copy_ipv4_id);
        let messages = harness.key(&names_state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::CopyPeerAddress(binding, _, value))]
            if binding == &names_binding && value == &address));
        for message in messages {
            assert_eq!(update(&mut names_state, message).units(), 0, "rendered IP grants no clipboard/native authority");
        }
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: Some(hostname.clone()), address: Some(address) });
        harness.settle(&mut names_state);
        assert_eq!(harness.inspect(&names_state).focused, [Id::from(copy_ipv4_id.clone())],
            "DNS becoming available must not replace the focused IPv4 control");
        let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(names_binding.clone())));
        let initial = harness.inspect(&names_state);
        let (_, viewport, content, _) = initial.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        let heading = initial.texts.iter().find(|(label, bounds)| label == "IP networking"
            && bounds.x >= content.x && bounds.x < content.x + content.width).unwrap().1;
        // Match the previous compact frame's 16px initial inset above the IP heading.
        // The controls must fit from one scroll origin, without per-control scrolling.
        let anchored_y = (heading.y - viewport.y - 16.0).max(0.0);
        harness.apply(&names_state, iced::advanced::widget::operate(
            iced::advanced::widget::operation::scrollable::scroll_to(body_id.clone(),
                scrollable::AbsoluteOffset { x: Some(0.0), y: Some(anchored_y) })));
        let both = harness.inspect(&names_state);
        let (_, viewport, _, offset) = both.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        assert!((offset.y - anchored_y).abs() <= 1.0, "dual-address comparison uses one fixed IP anchor");
        let visible = |bounds: Rectangle| Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds };
        let ipv4 = unified_control(&both, &copy_ipv4_id);
        let dns = unified_control(&both, &copy_hostname_id);
        let wide = size.width == 1280.0;
        assert_eq!(device_inspection::wide(&names_state), wide);
        if wide {
            assert!((ipv4.x + ipv4.width - dns.x - dns.width).abs() <= 1.0,
                "wide Copy actions share the inspector's trailing edge");
        }
        let _ = files_render_capture(&mut harness, &names_state, 1,
            &format!("device-mesh-dual-address-anchored-light-{}x{}.rgba", size.width as u32, size.height as u32));
        for (caption, control, copy, value) in [("IPv4 address", ipv4, "Copy IPv4 address", address.to_string()),
            ("Hostname", dns, "Copy hostname", hostname.clone())] {
            unified_visible(visible(control), *viewport, copy);
            unified_label_in_control(&both, copy, control);
            assert!(control.height >= 32.0, "the complete Copy hit area remains visible");
            let label = both.texts.iter().find(|(label, bounds)| label == caption
                && bounds.x >= content.x && bounds.x < content.x + content.width).unwrap().1;
            let value = both.texts.iter().find(|(text, bounds)| text == &value
                && bounds.x >= content.x && bounds.x < content.x + content.width).unwrap().1;
            assert!(label.x + label.width <= control.x, "caption stays before its own Copy action");
            if wide && caption == "IPv4 address" {
                // The wide inspector puts the value above its caption, with
                // Copy centered beside that complete two-line block.
                assert!(value.y + value.height <= label.y + 0.5);
                assert!((value.x - label.x).abs() <= 1.0);
                assert!(value.x + value.width <= control.x);
                let block_center = (value.y + label.y + label.height) / 2.0;
                assert!((block_center - control.y - control.height / 2.0).abs() <= 1.0,
                    "wide IPv4 block and Copy align: {value:?} {label:?} {control:?}");
            } else {
                assert!((label.y + label.height / 2.0 - control.y - control.height / 2.0).abs() <= 1.0,
                    "caption and Copy share a row: {label:?} {control:?}");
                if wide {
                    assert!(value.y + value.height <= control.y + 0.5,
                        "wide hostname uses the full line above its caption and Copy");
                } else {
                    assert!(value.y >= control.y + control.height - 0.5,
                        "compact value follows its caption and Copy");
                }
            }
            unified_visible(visible(label), *viewport, caption);
            unified_visible(visible(value), *viewport, "full address or hostname");
        }
        assert_eq!(both.focused, [Id::from(copy_ipv4_id.clone())]);
        assert!(harness.key(&names_state, key::Named::Tab).is_empty());
        assert_eq!(harness.inspect(&names_state).focused, [Id::from(copy_hostname_id.clone())],
            "Tab from Copy IPv4 reaches Copy hostname in the anchored viewport");
        let stale = harness.key(&names_state, key::Named::Enter);
        assert!(matches!(stale.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::CopyName(binding, _, value))]
            if binding == &names_binding && value == &hostname));
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: None, address: Some(address) });
        harness.settle(&mut names_state);
        assert!(harness.inspect(&names_state).focused.is_empty(), "the removed hostname control must not retarget focus");
        assert!(harness.key(&names_state, key::Named::Tab).is_empty());
        assert_eq!(harness.inspect(&names_state).focused.len(), 1, "ordinary Tab recovers after hostname withdrawal");
        harness.focus(&names_state, &copy_ipv4_id);
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: Some(hostname.clone()), address: Some(address) });
        harness.settle(&mut names_state);
        device_mesh_app::set_render_projection(&mut names_state, &names_binding,
            RenderProjection::Names { requested: true, locked: true, hostname: None, address: Some(address) });
        harness.settle(&mut names_state);
        let installed = harness.inspect(&names_state);
        assert_eq!(installed.focused, [Id::from(copy_ipv4_id)]);
        assert!(!installed.texts.iter().any(|(text, _)| text == &hostname || text == "Copy hostname"));
        for message in stale {
            assert_eq!(update(&mut names_state, message).units(), 0,
                "a withdrawn hostname must not grant clipboard/native authority");
        }
        reach_text(&mut harness, &names_state, &names_binding, "Copy IPv4 address");
        let messages = harness.key(&names_state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::DeviceMesh(device_mesh_app::Message::CopyPeerAddress(binding, _, value))]
            if binding == &names_binding && value == &address));
        assert!(installed.texts.iter().any(|(text, _)| text ==
            "Local device route installed. The other device must also enable IP networking"));
        assert!(!installed.texts.iter().any(|(text, _)| text == "IP route status not checked"));
        let _ = files_render_capture(&mut harness, &names_state, 1,
            &format!("device-mesh-connection-address-light-{}x{}.rgba", size.width as u32, size.height as u32));
        assert!(names_state.service_runtime.is_none() && names_state.swarm.is_none());

        let (mut idle_state, idle_binding) = fixture(RenderProjection::PeerAddress {
            phase: DeviceMeshPhase::Idle, address,
        }, size);
        harness.settle(&mut idle_state);
        let initial = harness.inspect(&idle_state);
        assert!(initial.texts.iter().any(|(text, _)| text == "Not connected"));
        assert!(initial.texts.iter().any(|(text, _)| text == "Edit connection setup"));
        assert!(!initial.texts.iter().any(|(text, _)| text.starts_with("Device names:")
            || text.starts_with("Review connection") || text.starts_with("Review selected devices")));
        let idle_id = |suffix| format!("device-mesh:{}:{}:{}:{suffix}", idle_binding.account_id,
            idle_binding.generation, idle_binding.device_id);
        let refresh = disabled_action_bounds(&mut harness, &idle_state, &idle_id("refresh"));
        let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(idle_binding.clone())));
        let (_, viewport, _, offset) = initial.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        unified_visible(Rectangle { x: refresh.x - offset.x, y: refresh.y - offset.y, ..refresh },
            *viewport, "idle IP refresh stays visible even with the service absent");
        let _ = files_render_capture(&mut harness, &idle_state, 1,
            &format!("device-mesh-idle-setup-closed-light-{}x{}.rgba", size.width as u32, size.height as u32));
        toggle_setup(&mut harness, &mut idle_state, &idle_binding, true);
        reach_text(&mut harness, &idle_state, &idle_binding, "Use device names on this computer");
        reach_text(&mut harness, &idle_state, &idle_binding, "Review selected devices (1)");
        disabled_action_bounds(&mut harness, &idle_state, &idle_id("review"));
        toggle_setup(&mut harness, &mut idle_state, &idle_binding, false);
        assert!(!harness.inspect(&idle_state).texts.iter().any(|(text, _)| text.starts_with("Device names:")
            || text.starts_with("Review connection") || text.starts_with("Review selected devices")));
    }
}
