// Included in dashboard_status_tests: actual widgets, font, scroll and keyboard
// probes, with presentation-only unit capabilities and inert Preview messages.
#[test]
fn subnet_publication_controls_fit_compact_and_wide_layouts() {
    use super::super::subnet_app::{self, PublicationProjection};
    for size in [Size::new(520.0, 480.0), Size::new(1280.0, 720.0)] {
        for (theme, theme_name) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            let mut state = unified_home_state(theme);
            state.public_key = "a".repeat(64);
            state.snapshot.local_public_key = state.public_key.clone();
            state.snapshot_loaded = true;
            state.snapshot_error = None;
            state.feature_generation = 17;
            state.snapshot.devices = vec![DeviceRecord {
                id: "b".repeat(64), name: "Studio desktop".into(), platform: "linux".into(),
                added_at: 1, last_seen_at: 1, current: false, revoked: false,
            }];
            drop(update(&mut state, Message::Resized(size.width)));
            let binding = device_details_binding(&state, &state.snapshot.devices[0]);
            device_inspection::enter(&mut state, binding.clone());
            let mut harness = Harness::with_bundled_font(size);
            for (projection, expected, controls) in [
                (PublicationProjection::Edit, "One canonical IPv4 CIDR per row. The complete list replaces the saved settings.",
                    vec![("review", "Review settings"), ("cancel", "Cancel")]),
                (PublicationProjection::Review, "Review shared subnet settings",
                    vec![("confirm", "Save on this computer"), ("cancel", "Cancel")]),
                (PublicationProjection::SendError, "Send was not confirmed. Saved settings are retained; retry explicitly.",
                    vec![("send", "Send settings to Studio desktop (bbbbbbbb...bbbbbbbb)")]),
                (PublicationProjection::Withdrawn, "Withdrawn on this computer. Delivery to other devices is unknown.",
                    vec![("send", "Send withdrawal to Studio desktop (bbbbbbbb...bbbbbbbb)")]),
                (PublicationProjection::Uncertain, "Local admission stopped; durable withdrawal is unconfirmed. Recover saved settings.",
                    vec![("recover", "Recover saved settings")]),
            ] {
                subnet_app::set_publication_projection(&mut state, &binding, projection);
                harness.settle(&mut state);
                let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(binding.clone())));
                let probe = harness.inspect(&state);
                assert!(probe.texts.iter().any(|(text, _)| text == expected));
                assert!(probe.texts.iter().any(|(text, _)| text == "Saving settings does not start a connection. Subnet access is experimental and not production-ready."));
                for (key, label) in controls {
                    let id = format!("subnet-publication:{}:{}:{}:{key}", binding.account_id, binding.generation, binding.device_id);
                    let probe = harness.inspect(&state);
                    let bounds = unified_control(&probe, &id);
                    let (_, viewport, _, _) = probe.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                    harness.apply(&state, iced::advanced::widget::operate(
                        iced::advanced::widget::operation::scrollable::scroll_to(body_id.clone(),
                            scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y - viewport.y).max(0.0)) })));
                    harness.focus(&state, &id);
                    let probe = harness.inspect(&state);
                    assert_eq!(probe.focused, [Id::from(id.clone())]);
                    let bounds = unified_control(&probe, &id);
                    unified_label_in_control(&probe, label, bounds);
                    let (_, viewport, _, offset) = probe.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                    unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport, label);
                    let messages = harness.key(&state, key::Named::Enter);
                    assert!(matches!(messages.as_slice(), [Message::Subnets(message)] if subnet_app::publication_preview_action(message) == Some(key)),
                        "focused publication controls emit inert presentation actions only");
                    let close = format!("centeral-control-36:{}", keyboard_target(Some(&Message::CloseModal)));
                    unified_visible(unified_control(&probe, &close), Rectangle::with_size(size), "fixed Close footer");
                }
                if matches!(projection, PublicationProjection::Edit | PublicationProjection::Review) {
                    let _ = files_render_capture(&mut harness, &state, 1,
                        &format!("subnet-settings-{theme_name}-{}-{}x{}.rgba", if matches!(projection, PublicationProjection::Edit) { "edit" } else { "review" }, size.width as u32, size.height as u32));
                }
                assert!(state.service_runtime.is_none());
            }
        }
    }
}

#[test]
fn subnet_review_stop_and_outcome_fit_compact_and_wide_layouts() {
    use super::super::subnet_app::{self, RenderProjection};
    use iced_winit::accessibility::SemanticRoleControl;
    use std::sync::{Arc, Mutex};
    struct CheckProbe { id: Id, rows: Arc<Mutex<Vec<(bool, bool)>>> }
    impl Operation<Message> for CheckProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) { visit(self); }
        fn custom(&mut self, id: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
            if id == Some(&self.id) && let Some(role) = value.downcast_mut::<SemanticRoleControl>() {
                self.rows.lock().unwrap().push((role.control.enabled, role.control.activate.is_some()));
            }
        }
    }
    fn fixture(theme: ThemeMode, size: Size) -> (State, DeviceDetailsBinding) {
        let mut state = unified_home_state(theme);
        state.public_key = "a".repeat(64);
        state.snapshot.local_public_key = state.public_key.clone();
        state.snapshot_loaded = true;
        state.snapshot_error = None;
        state.feature_generation = 17;
        state.snapshot.devices = vec![DeviceRecord {
            id: "b".repeat(64), name: "Studio desktop".into(), platform: "linux".into(),
            added_at: 1, last_seen_at: 1, current: false, revoked: false,
        }];
        drop(update(&mut state, Message::Resized(size.width)));
        let binding = device_details_binding(&state, &state.snapshot.devices[0]);
        device_inspection::enter(&mut state, binding.clone());
        (state, binding)
    }
    fn reach_control(harness: &mut Harness, state: &State, binding: &DeviceDetailsBinding,
        key: &str, label: &str, size: Size) {
        let id = format!("subnet:{}:{}:{}:{key}", binding.account_id, binding.generation, binding.device_id);
        let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(binding.clone())));
        let probe = harness.inspect(state);
        let bounds = unified_control(&probe, &id);
        let (_, viewport, _, _) = probe.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        harness.apply(state, iced::advanced::widget::operate(
            iced::advanced::widget::operation::scrollable::scroll_to(body_id.clone(),
                scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y - viewport.y).max(0.0)) })));
        harness.focus(state, &id);
        let probe = harness.inspect(state);
        assert_eq!(probe.focused, [Id::from(id.clone())], "the requested control owns focus");
        let bounds = unified_control(&probe, &id);
        unified_label_in_control(&probe, label, bounds);
        let (_, viewport, _, offset) = probe.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
        unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport, label);
        let messages = harness.key(state, key::Named::Enter);
        assert!(matches!(messages.as_slice(), [Message::Subnets(subnet_app::Message::Preview(_))]),
            "real focused control must emit only a presentation action");
        if key == "stop" {
            assert!(matches!(messages.as_slice(), [Message::Subnets(subnet_app::Message::Preview(subnet_app::Action::Stop(_)))]),
                "the reachable Stop control keeps its exact action while a nonterminal notice is shown");
        }
        // Do not dispatch fabricated review actions. There is no service review
        // or controller behind this model-rendering fixture.
        let close = format!("centeral-control-36:{}", keyboard_target(Some(&Message::CloseModal)));
        unified_visible(unified_control(&probe, &close), Rectangle::with_size(size), "fixed Close footer");
    }
    for size in [Size::new(520.0, 480.0), Size::new(1280.0, 720.0)] {
        for (theme, theme_name) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            let (mut state, binding) = fixture(theme, size);
            let mut harness = Harness::with_bundled_font(size);
            // The actual unconfigured app has no runtime: checking setup cannot
            // silently start a Provider or imply that the feature is available.
            harness.settle(&mut state);
            let compact = size.width == 520.0;
            assert_eq!(device_inspection::blocks_background(&state), compact);
            assert!(runtime_retry_button_action(&state).is_some());
            let offline_hint = if compact {
                "The local service is offline. Close details to use Retry now."
            } else {
                "The local service is offline. Use Retry now on this page."
            };
            assert_eq!(harness.inspect(&state).texts.iter().filter(|(text, _)| text == offline_hint).count(), 1,
                "offline guidance must describe the current inspection layout");
            let rows = Arc::new(Mutex::new(Vec::new()));
            harness.apply(&state, iced::advanced::widget::operate(CheckProbe {
                id: Id::from(format!("subnet-open:{}:{}:{}", binding.account_id, binding.generation, binding.device_id)),
                rows: rows.clone(),
            }));
            assert_eq!(*rows.lock().unwrap(), [(false, false)], "Check setup has no enabled semantic activation without a runtime");
            for (projection, expected, key, label) in [
                (RenderProjection::Loading, "Loading subnet information", "refresh", "Refresh subnet information"),
                (RenderProjection::Unavailable, "Subnet setup is unavailable on this device. Check the local service status.", "refresh", "Refresh subnet information"),
                (RenderProjection::Prefix, "192.168.30.0/24; expires 12 min 30 sec remaining at review", "review:192.168.30.0/24", "Review setup for 192.168.30.0/24"),
                (RenderProjection::Review, "Experimental subnet access. Not production-ready.", "confirm", "Set up local access"),
                (RenderProjection::IncomingRequests, "Requested subnet: 192.168.30.0/24; 12 min remaining at review", "incoming:request-1", "Review request for 192.168.30.0/24"),
                (RenderProjection::IncomingReview, "This computer's current subnet settings include the requested prefix. Linking devices or enabling their device-network connection does not authorize subnet forwarding.", "confirm", "Decline request"),
                (RenderProjection::IncomingAccessReview, "Up to 1,024 connections are tracked per session, including ended connections. When full, existing connections can continue but new ones cannot start.", "confirm", "Accept request"),
                (RenderProjection::Declining, "Finishing the subnet request decision", "stop", "Stop decision"),
                (RenderProjection::Declined, "Request declined locally. Session cleanup completed.", "dismiss-outcome", "Dismiss previous result"),
                (RenderProjection::NativeUnsupported, "Session negotiated; router forwarding is unavailable", "stop", "Stop subnet access"),
                (RenderProjection::RouterCapacityFull, "This subnet session cannot start new connections because its capacity is full. Existing connections remain available.", "stop", "Stop subnet access"),
                (RenderProjection::RouterObservationUnavailable, "Subnet connection capacity could not be checked. Availability for new connections is unknown.", "stop", "Stop subnet access"),
                (RenderProjection::Stopping, "Stopping subnet access", "stop", "Stop subnet access"),
                (RenderProjection::Cleanup, "Cleanup: The selected route still needs cleanup. Retry the original cleanup before starting another connection.", "retry", "Retry cleanup"),
                (RenderProjection::FinalError, "Previous subnet connection failed: The router did not finish negotiation. Cleanup completed.", "dismiss-outcome", "Dismiss previous result"),
            ] {
                subnet_app::set_render_projection(&mut state, &binding, projection);
                harness.settle(&mut state);
                let probe = harness.inspect(&state);
                let texts: Vec<_> = probe.texts.iter().filter(|(text, _)| text == expected).collect();
                assert_eq!(texts.len(), 1, "one exact state disclosure: {expected}");
                let body_id = Id::from(format!("management-modal-form:{:?}", Modal::DeviceDetails(binding.clone())));
                let (_, viewport, _, _) = probe.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                let bounds = texts[0].1;
                assert!(bounds.width > 0.0 && bounds.x >= viewport.x - 0.5
                    && bounds.x + bounds.width <= viewport.x + viewport.width - 8.0,
                    "state disclosure wraps within actual body: {bounds:?} {viewport:?}");
                for (y, point) in [((bounds.y - viewport.y).max(0.0), bounds.y),
                    ((bounds.y + bounds.height - viewport.y - viewport.height).max(0.0), bounds.y + bounds.height)] {
                    harness.apply(&state, iced::advanced::widget::operate(
                        iced::advanced::widget::operation::scrollable::scroll_to(body_id.clone(),
                            scrollable::AbsoluteOffset { x: Some(0.0), y: Some(y) })));
                    let after = harness.inspect(&state);
                    let (_, viewport, _, offset) = after.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                    let visible_point = point - offset.y;
                    assert!(visible_point >= viewport.y - 1.0 && visible_point <= viewport.y + viewport.height + 1.0,
                        "both ends of the disclosure are reachable: {expected}");
                }
                if matches!(projection, RenderProjection::IncomingAccessReview) {
                    for required in ["Linked device:", "Requested subnet: 192.168.30.0/24", "Device ID:",
                        "administrator approval", "temporary network, routing and firewall changes limited to this subnet",
                        "No Internet exit access", "Stop, wait for cleanup, then review a new request",
                        "no automatic restart", "Experimental subnet access. Not production-ready."] {
                        assert!(probe.texts.iter().any(|(text, _)| text.contains(required)), "missing scoped consent: {required}");
                    }
                    for hidden in ["Session: request-1", "TUN", "source NAT", "qualified as supported", "enabled receipt"] {
                        assert!(!probe.texts.iter().any(|(text, _)| text.contains(hidden)), "internal detail leaked: {hidden}");
                    }
                    assert!(!probe.texts.iter().any(|(text, _)| text == "Decline request"));
                }
                if matches!(projection, RenderProjection::IncomingReview) {
                    assert!(probe.texts.iter().any(|(text, _)| text == "Adds \"Centeral subnet packets\" to Apps to handle this decision."));
                    assert!(!probe.texts.iter().any(|(text, _)| text == "Accept request" || text == "Set up local access"),
                        "decline review never silently changes into an acceptance");
                }
                assert!(!probe.texts.iter().any(|(text, _)| text.to_lowercase().contains("publication")),
                    "protocol revisions remain in the exact controller review, not product copy");
                if matches!(projection, RenderProjection::RouterCapacityFull | RenderProjection::RouterObservationUnavailable) {
                    assert!(probe.texts.iter().any(|(text, _)| text == "Local route enabled; remote routing is not verified"));
                    assert!(!probe.texts.iter().any(|(text, _)| text.starts_with("Connection:") || text.starts_with("Cleanup:")),
                        "a nonterminal notice is not presented as operation or cleanup failure");
                    let rows = Arc::new(Mutex::new(Vec::new()));
                    harness.apply(&state, iced::advanced::widget::operate(CheckProbe {
                        id: Id::from(format!("subnet:{}:{}:{}:stop", binding.account_id, binding.generation, binding.device_id)),
                        rows: rows.clone(),
                    }));
                    assert_eq!(*rows.lock().unwrap(), [(true, true)], "Stop remains enabled and has a semantic action");
                    let after = harness.inspect(&state);
                    let (_, viewport, _, offset) = after.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                    unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport, expected);
                    if (theme_name == "light" && size.width == 520.0) || (theme_name == "dark" && size.width == 1280.0) {
                        let stage = if matches!(projection, RenderProjection::RouterCapacityFull) { "capacity-full" } else { "capacity-unknown" };
                        let _ = files_render_capture(&mut harness, &state, 1,
                            &format!("subnet-{stage}-{theme_name}-{}x{}.rgba", size.width as u32, size.height as u32));
                        // Capture sends a redraw: inspect its resulting scroll state
                        // without revealing or refocusing anything after the image.
                        let captured = harness.inspect(&state);
                        let notices: Vec<_> = captured.texts.iter().filter(|(text, _)| text == expected).collect();
                        assert_eq!(notices.len(), 1);
                        let bounds = notices[0].1;
                        let (_, viewport, _, offset) = captured.scrolls.iter().find(|entry| entry.0 == body_id).unwrap();
                        unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }, *viewport, expected);
                    }
                }
                reach_control(&mut harness, &state, &binding, key, label, size);
                if matches!(projection, RenderProjection::Review | RenderProjection::IncomingReview | RenderProjection::IncomingAccessReview) {
                    reach_control(&mut harness, &state, &binding, "cancel", "Cancel", size);
                }
                let capture = (theme_name == "light" && matches!(projection, RenderProjection::Review | RenderProjection::IncomingReview | RenderProjection::IncomingAccessReview))
                    || (theme_name == "dark" && matches!(projection, RenderProjection::Cleanup | RenderProjection::Declined));
                if capture {
                    let stage = match projection {
                        RenderProjection::IncomingReview => "incoming-review",
                        RenderProjection::IncomingAccessReview => "incoming-access-review",
                        RenderProjection::Declined => "declined",
                        RenderProjection::Review => "review",
                        _ => "cleanup",
                    };
                    let _ = files_render_capture(&mut harness, &state, 1,
                        &format!("subnet-{stage}-{theme_name}-{}x{}.rgba", size.width as u32, size.height as u32));
                }
                assert!(state.service_runtime.is_none());
            }
        }
    }
}
