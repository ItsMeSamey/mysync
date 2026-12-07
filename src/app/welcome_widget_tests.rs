#[test]
fn first_welcome_failure_keeps_create_identity_without_retargeting_retry() {
    use iced_winit::accessibility::{ControlRole, OpaqueId, SemanticRoleControl};

    struct Node {
        identity: OpaqueId,
        occurrence: OpaqueId,
        enabled: bool,
        focused: bool,
        actionable: bool,
    }

    struct Nodes<'a> {
        create_id: &'a Id,
        retry_id: &'a Id,
        create: Option<Node>,
        retry: Option<Node>,
    }

    impl Operation for Nodes<'_> {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn custom(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            value: &mut dyn std::any::Any,
        ) {
            let (slot, name) = if id == Some(self.create_id) {
                (&mut self.create, "Create account")
            } else if id == Some(self.retry_id) {
                (&mut self.retry, "Retry opening account")
            } else {
                return;
            };
            if let Some(row) = value.downcast_ref::<SemanticRoleControl>() {
                let control = &row.control;
                assert!(row.role == ControlRole::Button);
                assert_eq!(control.label, name);
                assert!(slot.replace(Node {
                    identity: control.identity,
                    occurrence: control.occurrence,
                    enabled: control.enabled,
                    focused: control.focused,
                    actionable: control.activate.is_some(),
                }).is_none(), "one mounted semantic button for {name}");
            }
        }
    }

    fn nodes(
        harness: &mut Harness,
        state: &State,
        create: &Id,
        retry: &Id,
    ) -> (Node, Option<Node>) {
        harness.with_ui(state, |ui, renderer| {
            let mut probe = Nodes {
                create_id: create, retry_id: retry, create: None, retry: None,
            };
            ui.operate(renderer, &mut probe);
            (probe.create.expect("mounted Create button"), probe.retry)
        })
    }

    fn measured(probe: &Probe, id: &str, label: &str) -> Rectangle {
        let bounds = unified_control(probe, id);
        unified_label_in_control(probe, label, bounds);
        let (_, viewport, _, offset) = probe.scrolls.iter()
            .find(|row| row.0 == Id::new("welcome-body"))
            .expect("mounted Welcome scroller");
        let visible = Rectangle {
            x: bounds.x - offset.x,
            y: bounds.y - offset.y,
            ..bounds
        };
        unified_visible(visible, *viewport, label);
        visible
    }

    fn pointer(
        harness: &mut Harness,
        state: &State,
        point: iced::Point,
        events: &[mouse::Event],
    ) -> Vec<Message> {
        harness.with_ui(state, |ui, renderer| {
            let mut messages = Vec::new();
            let events: Vec<_> = events.iter().cloned().map(iced::Event::Mouse).collect();
            let _ = ui.update(
                &events, mouse::Cursor::Available(point), renderer,
                &mut iced::advanced::clipboard::Null, &mut messages,
            );
            messages
        })
    }

    let mut state = empty_state();
    state.screen = Screen::Welcome;
    let mut harness = Harness::with_bundled_font(Size::new(520.0, 480.0));
    let create = primary_focus_id(&state, "centeral-control-0");
    let retry = primary_focus_id(&state, "centeral-open-account-retry");
    let create_id = Id::from(create.clone());
    let retry_id = Id::from(retry.clone());
    assert!(!state.account_open_retry_available);

    let initial = harness.inspect(&state);
    let create_point = measured(&initial, &create, "Create account").center();
    assert!(pointer(&mut harness, &state, create_point, &[
        mouse::Event::CursorMoved { position: create_point },
        mouse::Event::ButtonPressed(mouse::Button::Left),
    ]).is_empty());
    let (before, absent) = nodes(&mut harness, &state, &create_id, &retry_id);
    assert!(absent.is_none() && before.focused && before.enabled && before.actionable);
    let intent = harness.key(&state, key::Named::Enter);
    assert!(matches!(intent.as_slice(), [Message::CreateAccount]));
    let create_target = semantics::Target::from_message(&intent[0]).unwrap();

    // Model the already-admitted Create owner, without submitting the
    // observed intent or constructing an account task.
    state.account_operation = Some(AccountOperation::Create);
    state.pending_operation = Some("Creating account");
    let (pending, absent) = nodes(&mut harness, &state, &create_id, &retry_id);
    assert!(absent.is_none() && pending.focused && !pending.enabled && !pending.actionable);
    assert!(pending.identity == before.identity && pending.occurrence != before.occurrence);
    assert!(create_target.clone().resolve(&state).is_none());
    assert!(harness.key(&state, key::Named::Enter).is_empty());

    assert_eq!(update(
        &mut state, Message::AccountCreated(Err("Account storage unavailable".into())),
    ).units(), 0);
    assert!(state.account_open_retry_available);
    let inserted = harness.inspect(&state);
    let create_bounds = measured(&inserted, &create, "Create account");
    let retry_bounds = measured(&inserted, &retry, "Retry opening account");
    assert!(retry_bounds.y + retry_bounds.height <= create_bounds.y);
    assert_eq!(inserted.focused, [create_id.clone()]);
    let (after, added) = nodes(&mut harness, &state, &create_id, &retry_id);
    let added = added.expect("first failure inserts Retry");
    assert!(after.identity == before.identity && after.occurrence != pending.occurrence
        && after.occurrence != before.occurrence,
        "Create must keep its actual semantic node, not the old row position or permit");
    assert!(after.focused && after.enabled && after.actionable);
    assert!(added.identity != before.identity && !added.focused && added.enabled && added.actionable);

    // The press started on Create before the failure. Its release at
    // the newly mounted Retry must not activate that other control.
    let retry_point = retry_bounds.center();
    assert!(pointer(&mut harness, &state, retry_point, &[
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ]).is_empty());
    assert!(matches!(harness.key(&state, key::Named::Enter).as_slice(), [Message::CreateAccount]));
    assert!(matches!(create_target.resolve(&state), Some(Message::CreateAccount)));

    let retry_intent = pointer(&mut harness, &state, retry_point, &[
        mouse::Event::CursorMoved { position: retry_point },
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ]);
    assert!(matches!(retry_intent.as_slice(), [Message::RetryOpenAccount]));
    assert!(matches!(
        semantics::Target::from_message(&retry_intent[0]).unwrap().resolve(&state),
        Some(Message::RetryOpenAccount)
    ));
    assert_eq!(harness.inspect(&state).focused, [retry_id]);
    assert!(harness.key(&state, key::Named::Tab).is_empty());
    assert_eq!(harness.inspect(&state).focused, [create_id]);

    assert!(state.public_key.is_empty() && state.modal.is_none());
    assert!(state.pending_operation.is_none() && state.account_operation.is_none()
        && state.account_open_request.is_none());
    assert!(state.swarm.is_none() && state.service_runtime.is_none());
}

#[test]
fn mounted_welcome_centers_the_document_and_scrolls_its_short_viewport() {
    use iced_winit::accessibility::{SemanticText, TextRole};

    const BODY: &str = "welcome-body";
    const DISCLOSURE: &str = "centeral-control-2:";
    const EPSILON: f32 = 1.0;

    #[derive(Default)]
    struct WelcomeAnchors {
        body: Option<(Rectangle, Rectangle, Vector)>,
        next: Option<bool>,
        ancestry: Vec<bool>,
        mark: Option<Rectangle>,
        heading: Option<Rectangle>,
        status: Option<Rectangle>,
        disclosure: Option<Rectangle>,
    }

    impl Operation for WelcomeAnchors {
        fn scrollable(
            &mut self, id: Option<&Id>, bounds: Rectangle, content: Rectangle,
            offset: Vector, _: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            let welcome = id == Some(&Id::new(BODY));
            if welcome {
                assert!(self.body.replace((bounds, content, offset)).is_none());
            }
            assert!(self.next.replace(welcome).is_none());
        }

        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            // Scrollable::operate traverses only its content after reporting its offset.
            if let Some(welcome) = self.next.take() {
                self.ancestry.push(welcome);
                visit(self);
                self.ancestry.pop();
            } else {
                visit(self);
            }
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            if id == Some(&Id::new(DISCLOSURE)) {
                assert_eq!(self.ancestry.as_slice(), [true]);
                assert!(self.disclosure.replace(bounds).is_none());
            }
        }

        fn container(&mut self, _: Option<&Id>, bounds: Rectangle) {
            // The real 52 px Welcome mark is the first visible child.
            // Its two inner dots are smaller; no provisioned image is needed.
            if (bounds.width - 52.0).abs() <= 0.5
                && (bounds.height - 52.0).abs() <= 0.5
            {
                assert_eq!(self.ancestry.as_slice(), [true]);
                assert!(self.mark.replace(bounds).is_none(), "one Welcome mark");
            }
        }

        fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, data: &mut dyn std::any::Any) {
            let Some(text) = data.downcast_ref::<SemanticText>() else { return };
            let slot = if id == Some(&Id::new("welcome-heading")) {
                assert!(matches!(text.role, TextRole::Heading) && !text.announce);
                assert_eq!(text.value, "Centeral");
                &mut self.heading
            } else if id == Some(&Id::new("welcome-status")) {
                assert!(matches!(text.role, TextRole::Status) && text.announce);
                assert!(text.value.ends_with("End of Welcome diagnostic."));
                &mut self.status
            } else {
                return;
            };
            assert_eq!(self.ancestry.as_slice(), [true]);
            assert!(slot.replace(bounds).is_none(), "one semantic Welcome landmark");
        }
    }

    struct WelcomeGeometry {
        viewport: Rectangle,
        content: Rectangle,
        offset: Vector,
        mark: Rectangle,
        heading: Rectangle,
        disclosure: Rectangle,
        status: Rectangle,
    }

    fn observe_welcome(harness: &mut Harness, state: &State) -> WelcomeGeometry {
        harness.with_ui(state, |ui, renderer| {
            let mut anchors = WelcomeAnchors::default();
            ui.operate(renderer, &mut anchors);
            let (viewport, content, offset) = anchors.body.expect("the real Welcome scrollable");
            WelcomeGeometry {
                viewport,
                content,
                offset,
                mark: anchors.mark.expect("the mounted mark"),
                heading: anchors.heading.expect("the mounted heading"),
                disclosure: anchors.disclosure.expect("the mounted device disclosure"),
                status: anchors.status.expect("the mounted status card"),
            }
        })
    }

    fn bottom(bounds: Rectangle) -> f32 {
        bounds.y + bounds.height
    }

    fn within_pixel(actual: f32, expected: f32, label: &str) {
        assert!(
            (actual - expected).abs() <= EPSILON,
            "{label}: expected {expected}, observed {actual}"
        );
    }

    fn in_view(bounds: Rectangle, offset: Vector) -> Rectangle {
        Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds }
    }

    let mut state = empty_state();
    state.screen = Screen::Welcome;
    // One unchanged document must fit both tall sizes but overflow the
    // minimum. The unbroken status card ends after the last disclosure.
    state.status = Some((
        "Account could not open: diagnostic detail.\n".repeat(18)
            + "End of Welcome diagnostic.",
        false,
    ));
    let mut harness = Harness::with_bundled_font(Size::new(520.0, 840.0));
    let first = observe_welcome(&mut harness, &state);
    harness.size = Size::new(520.0, 1040.0);
    let second = observe_welcome(&mut harness, &state);

    for (frame, height) in [(&first, 840.0), (&second, 1040.0)] {
        within_pixel(frame.viewport.height, height, "actual viewport height");
        within_pixel(frame.content.height, frame.viewport.height, "viewport-height minimum");
        within_pixel(frame.offset.y, 0.0, "tall document is not scrolled");
        let top = frame.mark.y - frame.viewport.y;
        let bottom_gap = bottom(frame.viewport) - bottom(frame.status);
        assert!(top > 24.0 && bottom_gap > 24.0, "fixture must have movable slack");
        within_pixel(top, bottom_gap, "equal space above and below the actual document");
        assert!(bottom(frame.mark) < frame.heading.y);
        assert!(bottom(frame.disclosure) < frame.status.y);
    }

    let half_growth = (second.viewport.height - first.viewport.height) / 2.0;
    for (small, large) in [
        (first.mark.y, second.mark.y),
        (first.heading.y, second.heading.y),
        (first.disclosure.y, second.disclosure.y),
        (bottom(first.status), bottom(second.status)),
    ] {
        within_pixel(large - small, half_growth, "landmarks move together by half the extra height");
    }
    within_pixel(
        bottom(second.viewport) - bottom(second.status)
            - (bottom(first.viewport) - bottom(first.status)),
        half_growth,
        "the bottom gutter receives the other half",
    );

    harness.size = Size::new(520.0, 480.0);
    let short = observe_welcome(&mut harness, &state);
    within_pixel(short.viewport.height, 480.0, "minimum viewport");
    within_pixel(short.offset.y, 0.0, "minimum starts at the top");
    let extent = short.content.height - short.viewport.height;
    assert!(extent > 1.0 && extent < short.viewport.height);
    assert!(bottom(short.status) > bottom(short.viewport), "the mounted status tail starts below the fold");

    // Operate the real named viewport, not the window or the disclosure.
    // No account, provider, or modal intent is dispatched.
    harness.apply(&state, keyboard::scroll_page(BODY, true));
    let reached = observe_welcome(&mut harness, &state);
    within_pixel(reached.offset.y, extent, "named viewport reaches its scroll end");
    assert_eq!(reached.viewport, short.viewport);
    assert_eq!(reached.disclosure, short.disclosure, "local control bounds are not the viewport");
    assert_eq!(reached.status, short.status, "local status bounds are not the viewport");
    unified_visible(in_view(reached.disclosure, reached.offset), reached.viewport, "device disclosure");
    unified_visible(in_view(reached.status, reached.offset), reached.viewport, "diagnostic including its tail");

    harness.apply(&state, keyboard::scroll_page(BODY, false));
    let returned = observe_welcome(&mut harness, &state);
    within_pixel(returned.offset.y, 0.0, "named viewport returns to the top");
    assert!(state.modal.is_none() && state.pending_operation.is_none());
    assert!(state.account_operation.is_none() && state.account_open_request.is_none());
    assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.public_key.is_empty());
}
