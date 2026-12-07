fn app_services_record(owner: &str, port: u16) -> centeral_sdk::protocol::TunnelRecord {
    use centeral_sdk::protocol::{TunnelEndpointProtocol, TunnelRecord};
    TunnelRecord {
        endpoint_protocol: TunnelEndpointProtocol::Raw,
        owner_app: owner.into(),
        id: "shared".into(),
        display_name: "Preview".into(),
        transport: TunnelTransport::Tcp,
        host: "localhost".into(),
        port,
        allowed: Vec::new(),
    }
}

#[test]
fn app_services_uses_the_selected_owner_in_both_layouts_and_first_exact_duplicate() {
    use iced_winit::accessibility::{ControlRole, SemanticRoleControl};
    #[derive(Default)]
    struct Rows(Vec<(Id, Option<bool>, String)>);
    impl Operation for Rows {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, id: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
            if let Some(item) = value.downcast_ref::<SemanticRoleControl>()
                && item.role == ControlRole::ListItem
            {
                self.0.push((id.unwrap().clone(), item.selected, item.control.label.clone()));
            }
        }
    }
    fn row_id(owner: &str) -> String {
        let action = Message::SelectTunnel(owner.into(), "shared".into());
        format!("centeral-control-39:{}", keyboard_target(Some(&action)))
    }
    let mut state = unified_home_state(ThemeMode::Light);
    state.tab = Tab::Apps;
    state.snapshot.tunnels.clear();
    state.selected_tunnel = None;
    let chrome = DESKTOP_SIDEBAR_WIDTH + 2.0 * f32::from(DESKTOP_WORKSPACE_PADDING);
    let split = chrome + LIST_SPLIT_WIDTH;
    let mut h = Harness::with_bundled_font(Size::new(split, 880.0));
    h.focus(&state, "integrations-app-services");
    let [open]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().unwrap();
    assert!(matches!(open, Message::TabChanged(Tab::AppTunnels)));
    h.dispatch(&mut state, open);
    let empty = h.inspect(&state);
    for label in ["No services are exposed.", "Select a tunnel.", "Back to integrations"] {
        assert!(empty.texts.iter().any(|(t, _)| t == label));
    }

    state.snapshot.tunnels = vec![app_services_record("alpha", 4001), app_services_record("beta", 4002)];
    // Same displayed name and local service ID. Reordering rows while wide
    // must retain focus on the full (owner, ID), not on the original position.
    h.focus(&state, &row_id("beta"));
    state.snapshot.tunnels.swap(0, 1);
    assert_eq!(h.inspect(&state).focused, [Id::from(row_id("beta"))]);
    let [select]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().unwrap();
    assert!(matches!(&select, Message::SelectTunnel(app, id) if app == "beta" && id == "shared"));
    h.dispatch(&mut state, select);
    for (w, wide) in [(split - 1.0, false), (split, true)] {
        h.size.width = w;
        h.dispatch(&mut state, Message::Resized(w));
        let p = h.inspect(&state);
        let (_, viewport, _, _) = p.scrolls.iter().find(|s| s.0 == Id::new("dashboard-page")).unwrap();
        assert!((viewport.width - (w - chrome)).abs() < 0.51);
        let first = unified_control(&p, &row_id("beta"));
        let last = unified_control(&p, &row_id("alpha"));
        assert!(last.y >= first.y + first.height);
        let target = p.texts.iter().find(|(t, _)| t == "localhost:4002").unwrap().1;
        if wide {
            assert!(target.x >= last.x + last.width, "detail beside the list at equality");
        } else {
            assert!(target.y >= last.y + last.height && target.x < last.x + last.width,
                    "detail below the list just under the inner breakpoint");
        }
    }
    state.snapshot.tunnels.push(app_services_record("beta", 4003));
    let mut rows = Rows::default();
    h.with_ui(&state, |ui, renderer| ui.operate(renderer, &mut rows));
    let expected = [("beta", 4002, true), ("alpha", 4001, false), ("beta", 4003, true)];
    assert_eq!(rows.0.len(), expected.len());
    for ((id, selected, label), (owner, port, active)) in rows.0.iter().zip(expected) {
        assert_eq!(*id, Id::from(row_id(owner)));
        assert_eq!(*selected, Some(active));
        assert_eq!(label, &format!("Preview. TCP · localhost:{port} · 0 access grants"));
    }
    let p = h.inspect(&state);
    assert!(p.texts.iter().any(|(t, _)| t == "localhost:4002"));
    assert!(!p.texts.iter().any(|(t, _)| t == "localhost:4003"));
    h.focus(&state, "integrations-back");
    let [back]: [Message; 1] = h.key(&state, key::Named::Space).try_into().unwrap();
    assert!(matches!(back, Message::TabChanged(Tab::Apps)));
    h.dispatch(&mut state, back);
    assert!(h.inspect(&state).has("integrations-app-services"));
}

#[test]
fn app_services_grant_targets_and_close_stay_bound_to_the_visible_service() {
    use centeral_sdk::protocol::AccountRecord;
    let mut state = unified_home_state(ThemeMode::Light);
    state.tab = Tab::AppTunnels;
    let mut service = app_services_record("beta", 4002);
    let principal = "ab".repeat(32);
    let group = Target::Group { group_id: principal.clone() };
    let account = Target::Account { public_key: principal.clone() };
    service.allowed.push(group.clone());
    state.selected_tunnel = Some((service.owner_app.clone(), service.id.clone()));
    state.snapshot.tunnels = vec![app_services_record("alpha", 4001), service];
    state.snapshot.people = vec![
        AccountRecord { public_key: "bc".repeat(32), display_name: Some("Blocked".into()),
            status: ConnectionStatus::Blocked, connected_at: None },
        AccountRecord { public_key: principal.clone(), display_name: Some("Team".into()),
            status: ConnectionStatus::Connected, connected_at: None },
    ];
    state.snapshot.groups = vec![GroupRecord {
        id: principal, name: "Team".into(), members: Vec::new(), resources: Vec::new(), created_at: 1,
    }];
    state.snapshot.devices.clear();
    let id_for = |target, allow| {
        let msg = Message::SetTunnelAccess("beta".into(), "shared".into(), target, allow);
        format!("centeral-control-40:{}", keyboard_target(Some(&msg)))
    };
    let grant = id_for(account.clone(), true);
    let revoke = id_for(group.clone(), false);
    let close = format!("centeral-control-15:{}", keyboard_target(Some(&Message::RequestDestructive(
        DestructiveAction::CloseTunnel("beta".into(), "shared".into()),
    ))));
    let mut h = Harness::with_bundled_font(Size::new(1280.0, 1000.0));
    h.settle(&mut state);
    let p = h.inspect(&state);
    let a = unified_control(&p, &grant);
    let g = unified_control(&p, &revoke);
    assert!(g.y >= a.y + a.height);
    unified_label_in_control(&p, "Grant access", a);
    unified_label_in_control(&p, "Revoke access", g);
    assert!(!p.texts.iter().any(|(t, _)| t == "Blocked"));
    h.focus(&state, &revoke);
    assert!(matches!(h.key(&state, key::Named::Space).as_slice(),
        [Message::SetTunnelAccess(app, id, who, false)] if app == "beta" && id == "shared" && who == &group));
    h.focus(&state, &close);
    assert!(matches!(h.key(&state, key::Named::Enter).as_slice(),
        [Message::RequestDestructive(DestructiveAction::CloseTunnel(app, id))]
        if app == "beta" && id == "shared"));
    // Capture intents only. In particular, do not reduce an access edit or a close request.
    let p = h.inspect(&state);
    let (.., offset) = p.scrolls.iter().find(|s| s.0 == Id::new("dashboard-page")).unwrap();
    let point = unified_control(&p, &grant).center() - *offset;
    let pointer = |h: &mut Harness, state: &State, down: bool| {
        h.with_ui(state, |ui, renderer| {
            let mut messages = Vec::new();
            let event = if down { mouse::Event::ButtonPressed(mouse::Button::Left) }
                else { mouse::Event::ButtonReleased(mouse::Button::Left) };
            let (_, statuses) = ui.update(&[iced::Event::Mouse(event)], mouse::Cursor::Available(point),
                renderer, &mut iced::advanced::clipboard::Null, &mut messages);
            if down { assert_eq!(statuses, [iced::event::Status::Captured]); }
            messages
        })
    };
    assert!(pointer(&mut h, &state, true).is_empty());
    state.pending_operation = Some("Updating tunnel access");
    let busy = h.inspect(&state);
    for id in [&grant, &revoke, &close] { assert!(!busy.has(id)); }
    for label in ["Grant access", "Revoke access", "Close tunnel"] {
        assert!(busy.texts.iter().any(|(t, _)| t == label));
    }
    state.pending_operation = None;
    let restored = h.inspect(&state);
    let (.., offset) = restored.scrolls.iter().find(|s| s.0 == Id::new("dashboard-page")).unwrap();
    assert!(unified_control(&restored, &grant).contains(point + *offset));
    assert!(pointer(&mut h, &state, false).is_empty());
    assert!(pointer(&mut h, &state, true).is_empty());
    assert!(matches!(pointer(&mut h, &state, false).as_slice(),
        [Message::SetTunnelAccess(app, id, who, true)] if app == "beta" && id == "shared" && who == &account));
    assert!(state.pending_operation.is_none() && state.pending_destructive.is_none() && state.modal.is_none());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}
