#[test]
fn mounted_shell_drops_drawer_press_on_resize_and_scopes_pending_logout() {
    use iced_winit::accessibility::{OpaqueId, SemanticRoleControl};

    const MENU: &str = "centeral-control-4:";
    const ACCOUNT: &str = "centeral-control-3:Account";
    const SETTINGS: &str = "centeral-control-5:Account";
    const LOGOUT: &str = "centeral-control-18:";
    const CLOSE: &str = "centeral-control-36:";
    let compact = Size::new(759.0, 700.0);
    let wide = Size::new(760.0, 700.0);

    #[derive(Debug)]
    struct Receipt {
        occurrence: OpaqueId,
        enabled: bool,
        actionable: bool,
        bounds: Rectangle,
    }

    fn receipt(h: &mut Harness, state: &State, id: &str) -> Option<Receipt> {
        struct Find(Id, Option<Receipt>);
        impl Operation for Find {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, data: &mut dyn std::any::Any) {
                if id == Some(&self.0)
                    && let Some(row) = data.downcast_ref::<SemanticRoleControl>()
                {
                    assert!(self.1.replace(Receipt {
                        occurrence: row.control.occurrence,
                        enabled: row.control.enabled,
                        actionable: row.control.activate.is_some(),
                        bounds,
                    }).is_none(), "duplicate mounted receipt: {:?}", self.0);
                }
            }
        }
        h.with_ui(state, |ui, renderer| {
            let mut find = Find(Id::from(id.to_owned()), None);
            ui.operate(renderer, &mut find);
            find.1
        })
    }

    fn pointer(
        h: &mut Harness,
        state: &State,
        point: iced::Point,
        events: &[mouse::Event],
    ) -> (Vec<Message>, Vec<iced::event::Status>) {
        h.with_ui(state, |ui, renderer| {
            let mut input = vec![iced::Event::Mouse(mouse::Event::CursorMoved { position: point })];
            input.extend(events.iter().cloned().map(iced::Event::Mouse));
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &input,
                mouse::Cursor::Available(point),
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages.retain(|message| !matches!(message, Message::NavigationHovered(_)));
            (messages, statuses)
        })
    }

    fn enter(h: &mut Harness, state: &State, id: &str) -> Message {
        h.focus(state, id);
        let [message]: [Message; 1] = h.key(state, key::Named::Enter).try_into().expect("one real activation");
        message
    }

    fn escape(h: &mut Harness, state: &mut State) {
        let event = iced::Event::Keyboard(keys::Event::KeyPressed {
            key: keys::Key::Named(key::Named::Escape),
            modified_key: keys::Key::Named(key::Named::Escape),
            physical_key: key::Physical::Code(key::Code::Escape),
            location: keys::Location::Standard,
            modifiers: keys::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let (messages, statuses) = h.event(state, std::slice::from_ref(&event));
        assert!(messages.is_empty());
        let message = key_event(event, statuses[0], iced::window::Id::unique())
            .expect("ordinary Escape subscription routing");
        assert!(matches!(message, Message::Escape | Message::CapturedEscape));
        h.dispatch(state, message);
    }

    fn open_menu(h: &mut Harness, state: &mut State) {
        let message = enter(h, state, MENU);
        assert!(matches!(message, Message::ToggleNavigation));
        h.dispatch(state, message);
        assert!(state.navigation_open);
        assert_eq!(keyboard_focus_scope(state), Some(Id::new("navigation-panel")));
        assert!(receipt(h, state, ACCOUNT).is_none(), "drawer covers the topbar");
    }

    let down = mouse::Event::ButtonPressed(mouse::Button::Left);
    let up = mouse::Event::ButtonReleased(mouse::Button::Left);
    let mut state = unified_home_state(ThemeMode::Light);
    let mut h = Harness::with_bundled_font(compact);
    h.settle(&mut state);

    open_menu(&mut h, &mut state);
    let old = receipt(&mut h, &state, SETTINGS).expect("real drawer Settings control");
    assert!(old.enabled && old.actionable);
    let (messages, statuses) = pointer(&mut h, &state, old.bounds.center(), std::slice::from_ref(&down));
    assert!(messages.is_empty(), "press alone does not activate a stock button");
    assert_eq!(statuses.last(), Some(&iced::event::Status::Captured));
    assert_eq!(h.inspect(&state).focused, [Id::new(SETTINGS)]);

    h.size = wide;
    h.dispatch(&mut state, Message::Resized(wide.width));
    assert!(!state.navigation_open && keyboard_focus_scope(&state).is_none());
    let rail = receipt(&mut h, &state, SETTINGS).expect("replacement wide Settings control");
    assert!(rail.enabled && rail.actionable);
    assert_ne!(rail.occurrence, old.occurrence);
    let probe = h.inspect(&state);
    assert!(!probe.has(MENU));
    assert!(!probe.focused.contains(&Id::new(SETTINGS)));
    let (messages, _) = pointer(&mut h, &state, rail.bounds.center(), std::slice::from_ref(&up));
    assert!(messages.is_empty(), "old press cannot release onto replacement Settings");
    assert_eq!(state.tab, Tab::Overview);

    h.size = compact;
    h.dispatch(&mut state, Message::Resized(compact.width));
    assert!(!state.navigation_open && receipt(&mut h, &state, SETTINGS).is_none());
    let topbar = receipt(&mut h, &state, ACCOUNT).expect("returned compact account control");
    assert!(topbar.enabled && topbar.actionable);
    let account_point = topbar.bounds.center();
    open_menu(&mut h, &mut state);
    let drawer_settings = receipt(&mut h, &state, SETTINGS).expect("new drawer control");
    assert_ne!(drawer_settings.occurrence, old.occurrence);
    // Click the same coordinate that belongs to Account when the scrim is absent.
    let (messages, _) = pointer(&mut h, &state, account_point, &[down.clone(), up.clone()]);
    let [dismiss]: [Message; 1] = messages.try_into().expect("only the scrim handles the covered hit");
    assert!(matches!(dismiss, Message::ToggleNavigation));
    h.dispatch(&mut state, dismiss);
    assert!(!state.navigation_open);
    assert_eq!(state.tab, Tab::Overview);

    open_menu(&mut h, &mut state);
    let settings = receipt(&mut h, &state, SETTINGS).unwrap().bounds.center();
    let (messages, _) = pointer(&mut h, &state, settings, &[down.clone(), up.clone()]);
    let [route]: [Message; 1] = messages.try_into().expect("one fresh Settings activation");
    assert!(matches!(route, Message::TabChanged(Tab::Account)));
    h.dispatch(&mut state, route);
    assert_eq!(state.tab, Tab::Account);
    assert!(!state.navigation_open);

    // Capture the actual Settings launcher before covering its page. Deliver it
    // to exercise the existing modal-over-drawer stacking and focus priority.
    let logout = enter(&mut h, &state, LOGOUT);
    assert!(matches!(logout, Message::OpenModal(Modal::ConfirmLogout)));
    open_menu(&mut h, &mut state);
    let drawer_focus = h.inspect(&state).focused;
    assert_eq!(drawer_focus.len(), 1);
    h.dispatch(&mut state, logout);
    assert_eq!(state.modal, Some(Modal::ConfirmLogout));
    assert_eq!(keyboard_focus_scope(&state), Some(Id::new("management-modal")));
    assert!(receipt(&mut h, &state, SETTINGS).is_none());
    assert!(receipt(&mut h, &state, LOGOUT).is_none());

    let confirm = primary_focus_id(&state, "centeral-control-35");
    let ready = receipt(&mut h, &state, &confirm).expect("real logout confirmation");
    assert!(ready.enabled && ready.actionable);
    // Another pending operation disables confirmation; no logout is admitted
    // or dispatched, and the fixture never starts service work.
    state.pending_operation = Some("Fixture operation pending");
    h.settle(&mut state);
    let disabled = receipt(&mut h, &state, &confirm).unwrap();
    assert!(!disabled.enabled && !disabled.actionable);
    assert_ne!(ready.occurrence, disabled.occurrence);
    assert!(!h.inspect(&state).has(&confirm));
    let (messages, _) = pointer(&mut h, &state, disabled.bounds.center(), &[down, up]);
    assert!(messages.is_empty(), "disabled primary must not activate or hit the backdrop");
    h.focus(&state, CLOSE);
    assert!(h.key(&state, key::Named::Tab).is_empty());
    assert_eq!(h.inspect(&state).focused, [Id::new(CLOSE)]);

    escape(&mut h, &mut state);
    assert!(state.modal.is_none() && state.navigation_open);
    assert_eq!(keyboard_focus_scope(&state), Some(Id::new("navigation-panel")));
    assert_eq!(h.inspect(&state).focused, drawer_focus);
    assert!(receipt(&mut h, &state, &confirm).is_none());
    escape(&mut h, &mut state);
    assert!(!state.navigation_open && keyboard_focus_scope(&state).is_none());
    assert_eq!(state.tab, Tab::Account);
    assert_eq!(state.pending_operation, Some("Fixture operation pending"));
    assert!(!state.logging_out && state.service_runtime.is_none() && state.swarm.is_none());
}
