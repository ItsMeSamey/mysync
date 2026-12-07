#[test]
fn apps_search_preserves_snapshot_row_counts_and_the_unfiltered_inspector() {
    use centeral_sdk::protocol::{AppRecord, ResourceKey, ResourceRecord};
    use iced::advanced::widget::operation::TextInput;
    use iced_winit::accessibility::{ControlRole, SemanticRoleControl};

    const OWNER: &str = "suite.canvas";
    const SEARCH: &str = "apps-search";
    const SERVICES: &str = "integrations-app-services";
    type Row = (&'static str, &'static str, &'static str);
    const ROWS: [Row; 4] = [
        (OWNER, "Canvas", "2 resources"),
        ("notes.log", "Journal", "1 resource"),
        ("qM.editor", "Canvas", "0 resources"),
        (OWNER, "Quartz", "2 resources"),
    ];

    // Keep occurrences, not an ID -> bounds map: two buttons can legitimately
    // select the same app ID while displaying different snapshot records.
    struct Read {
        identity_id: Id,
        identity: Option<Rectangle>,
        input: Vec<String>,
        rows: Vec<(Id, Rectangle, String, Option<bool>)>,
    }
    impl Operation for Read {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if id == Some(&self.identity_id) {
                self.identity = Some(bounds);
            }
        }
        fn text_input(&mut self, id: Option<&Id>, _: Rectangle, input: &mut dyn TextInput) {
            if id == Some(&Id::new(SEARCH)) {
                self.input.push(input.text().to_owned());
            }
        }
        fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, value: &mut dyn std::any::Any) {
            if let Some(row) = value.downcast_ref::<SemanticRoleControl>()
                && row.role == ControlRole::ListItem
            {
                self.rows.push((
                    id.expect("app row keyboard ID").clone(), bounds,
                    row.control.label.clone(), row.selected,
                ));
            }
        }
    }

    fn frame(h: &mut Harness, state: &State, query: &str, expected: &[Row], empty: Option<&str>) {
        let mut read = Read {
            identity_id: Id::from(app_navigation_id(state, OWNER, "identity")),
            identity: None, input: Vec::new(), rows: Vec::new(),
        };
        let mut probe = Probe::default();
        h.with_ui(state, |ui, renderer| {
            ui.operate(renderer, &mut read);
            ui.operate(renderer, &mut probe);
        });
        assert_eq!(state.app_search, query);
        assert_eq!(read.input, [if query.is_empty() { "Search apps…" } else { query }]);
        let search = unified_control(&probe, SEARCH);
        let services = unified_control(&probe, SERVICES);
        unified_label_in_control(&probe, "App services", services);
        assert!(search.x + search.width <= services.x + 0.5);

        let mut bottom = (search.y + search.height).max(services.y + services.height);
        assert_eq!(read.rows.len(), expected.len(), "visible rows for {query:?}");
        for ((id, bounds, label, selected), &(app, name, count)) in read.rows.iter().zip(expected) {
            assert_eq!(*id, Id::from(app_row_id(app)));
            assert_eq!(*label, format!("{name}. {count}"));
            assert_eq!(*selected, Some(state.selected_app.as_deref() == Some(app)));
            assert!(probe.control_bounds.contains(&(id.clone(), *bounds)));
            assert!(bounds.y >= bottom - 0.5, "out-of-order row: {app} / {name}");
            unified_label_in_control(&probe, name, *bounds);
            unified_label_in_control(&probe, count, *bounds);
            bottom = bounds.y + bounds.height;
        }
        let mut notices = probe.texts.iter().filter(|(t, _)|
            matches!(t.as_str(), "No matching apps." | "No apps have registered yet.")
        );
        let notice = notices.next();
        assert_eq!(notice.map(|(text, _)| text.as_str()), empty);
        assert!(notices.next().is_none());
        if let Some((_, bounds)) = notice {
            assert!(bounds.y >= bottom - 0.5 && bounds.x >= search.x - 0.5
                && bounds.x + bounds.width <= services.x + services.width + 0.5);
        }

        if state.snapshot.apps.is_empty() {
            assert!(read.identity.is_none());
            assert!(probe.texts.iter().any(|(t, _)| t == "Select an app."));
        } else {
            // Even when only the second occurrence matches, the wide inspector
            // resolves the selected ID against the original, unfiltered inventory.
            assert_eq!(state.selected_app.as_deref(), Some(OWNER));
            let identity = read.identity.expect("selected owner's detail identity");
            unified_label_in_control(&probe, "Canvas", identity);
            unified_label_in_control(&probe, OWNER, identity);
        }
        assert_eq!(state.tab, Tab::Apps);
        assert!(state.pending_operation.is_none() && state.snapshot_request.is_none());
        assert!(state.pending_destructive.is_none() && state.pending_permission.is_none());
        assert!(state.service_startup.is_none() && state.swarm_startup.is_none());
        assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.modal.is_none());
    }

    let mut state = unified_home_state(ThemeMode::Light);
    state.tab = Tab::Apps;
    state.selected_app = Some(OWNER.into());
    state.snapshot.apps = ROWS.iter().map(|&(id, name, _)| AppRecord {
        id: id.into(), display_name: name.into(), protocols: Vec::new(),
    }).collect();
    // The repeated key is two snapshot entries. All four have the same local
    // resource ID, but only exact app ownership contributes to each subtitle.
    state.snapshot.resources = [OWNER, "suite.CANVAS", "notes.log", OWNER].map(|app| ResourceRecord {
        key: ResourceKey { app_id: app.into(), resource_id: "prefs".into() },
        display_name: "Preferences".into(), kind: ResourceKind::KeyValue,
        public_key: "ab".repeat(32), metadata: Default::default(),
    }).into();
    sync_navigation_highlights(&mut state);
    let mut h = Harness::with_bundled_font(Size::new(1280.0, 800.0));
    h.settle(&mut state);
    h.focus(&state, SERVICES);
    let [services]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().expect("one services intent");
    assert!(matches!(services, Message::TabChanged(Tab::AppTunnels)));
    h.focus(&state, SEARCH);
    frame(&mut h, &state, "", &ROWS, None);

    for (typed, code, query, rows) in [
        ("q", key::Code::KeyQ, "q", &ROWS[2..]),
        ("u", key::Code::KeyU, "qu", &ROWS[3..]),
        ("x", key::Code::KeyX, "qux", &ROWS[0..0]),
    ] {
        let (messages, statuses) = h.event(&state, &[iced::Event::Keyboard(keys::Event::KeyPressed {
            key: keys::Key::Character(typed.into()), modified_key: keys::Key::Character(typed.into()),
            physical_key: key::Physical::Code(code), location: keys::Location::Standard,
            modifiers: keys::Modifiers::empty(), text: Some(typed.into()), repeat: false,
        })]);
        assert_eq!(statuses, [iced::event::Status::Captured]);
        let [edit]: [Message; 1] = messages.try_into().expect("one search edit and no action");
        assert!(matches!(&edit, Message::AppSearchChanged(value) if value == query));
        assert_eq!(update(&mut state, edit).units(), 0);
        frame(&mut h, &state, query, rows, rows.is_empty().then_some("No matching apps."));
    }

    // Same retained editor and nonempty query; the empty inventory, not the
    // filter or the now-dangling resources, determines which guidance appears.
    state.snapshot.apps.clear();
    state.selected_app = None;
    frame(&mut h, &state, "qux", &[], Some("No apps have registered yet."));
}

#[test]
fn apps_review_cancel_retains_focus_across_the_list_split_after_back() {
    fn built(h: &mut Harness, state: &State, compact: bool, expected: [bool; 2]) -> Probe {
        APPS_PANE_BUILDS.with(|cell| {
            cell.set([[0; 2]; 2]);
            let probe = h.inspect(state); // rebuild/draw the full root with its retained cache
            let counts = cell.replace([[0; 2]; 2])[compact as usize];
            assert_eq!(counts.map(|n| n != 0), expected, "list/detail builder entries: {counts:?}");
            probe
        })
    }

    // Both windows have the desktop rail; only the width *inside* the workspace
    // crosses the Apps split. Use one mounted root and its retained widget cache.
    let chrome = DESKTOP_SIDEBAR_WIDTH + 2.0 * f32::from(DESKTOP_WORKSPACE_PADDING);
    let split = chrome + LIST_SPLIT_WIDTH;
    let (mut state, app) = app_removal_review_render_state();
    let mut h = Harness::with_bundled_font(Size::new(split - 1.0, 720.0));
    h.settle(&mut state);
    let row = app_row_id(&app.id);
    let back = app_navigation_id(&state, &app.id, "back");
    assert!(!app_details_requested(&state));
    let initial = built(&mut h, &state, true, [true, false]);
    assert!(initial.has(&row) && !initial.has(&back));

    // This stock helper admits the actual preparation but drops the read task unpolled.
    let (remove, request, prepared) =
        app_removal_review_start_unpolled(&mut h, &mut state, &app.id);
    let (sequence, cancelled) = managed_app::preparation_view(&state, &app.id).unwrap();
    assert!(!cancelled);
    let cancel = app_removal_review_cancel_id(&state, sequence);
    let detail_only = built(&mut h, &state, true, [false, true]);
    assert!(!detail_only.has(&row) && detail_only.has(&back) && detail_only.has(&cancel));

    h.focus(&state, &back);
    let [message]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().expect("one Back");
    assert!(matches!(&message, Message::BackToAppList(id) if id == &app.id));
    h.dispatch(&mut state, message);
    assert!(!app_details_requested(&state));
    assert_eq!(h.inspect(&state).focused, [Id::from(row.clone())]);

    // Cancel is not a resize fallback. Focus it once, not after each reflow.
    h.focus(&state, &cancel);
    for (width, wide) in [(split, true), (split - 1.0, false)] {
        h.size.width = width;
        h.dispatch(&mut state, Message::Resized(width));
        let p = built(&mut h, &state, !wide, [true, true]);
        assert_eq!(p.focused, [Id::from(cancel.clone())]);
        assert!(!p.has(&remove));
        let list = unified_control(&p, &row);
        let control = unified_control(&p, &cancel);
        if wide {
            assert!(control.x >= list.x + list.width, "review beside the list");
        } else {
            assert!(
                control.y >= list.y + list.height
                    && control.x >= list.x
                    && control.x < list.x + list.width,
                "review below the list"
            );
        }
        let (_, page, _, offset) = p.scrolls.iter()
            .find(|s| s.0 == Id::new("dashboard-page"))
            .expect("mounted Apps viewport");
        assert!((page.width - (width - chrome)).abs() <= 0.5);
        unified_label_in_control(&p, "Cancel review", control);
        unified_visible(
            Rectangle { x: control.x - offset.x, y: control.y - offset.y, ..control },
            *page,
            "retained Cancel review",
        );
    }

    let [message]: [Message; 1] = h.key(&state, key::Named::Space).try_into().expect("one Cancel");
    assert!(matches!(&message, Message::CancelAppRemovalReview(id) if *id == sequence));
    h.dispatch(&mut state, message);
    assert_eq!(managed_app::preparation_view(&state, &app.id), Some((sequence, true)));
    let cancelling = h.inspect(&state);
    assert!(!cancelling.has(&cancel));
    assert_eq!(cancelling.focused, [Id::from(back.clone())]);
    // The stock cancellation focus is Back, not the row. Return via that
    // still-mounted control before delivering the unpolled read's fixture result.
    let [message]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().expect("one Back");
    assert!(matches!(&message, Message::BackToAppList(id) if id == &app.id));
    h.dispatch(&mut state, message);
    assert_eq!(h.inspect(&state).focused, [Id::from(row.clone())]);
    h.dispatch(
        &mut state,
        Message::ManagedAppRemovalPrepared(Box::new((request, Ok(prepared)))),
    );
    let list_only = built(&mut h, &state, true, [true, false]);
    assert!(!list_only.has(&back) && !list_only.has(&cancel));
    assert_eq!(list_only.focused, [Id::from(row.clone())]);
    h.size.width = split;
    h.dispatch(&mut state, Message::Resized(split));
    let wide = built(&mut h, &state, false, [true, true]);
    assert!(wide.has(&row) && wide.has(&remove) && !wide.has(&cancel));
    assert_eq!(wide.focused, [Id::from(row)]);
    assert!(managed_app::is_quiescent(&state) && state.pending_operation.is_none());
    assert!(state.modal.is_none() && state.pending_destructive.is_none());
}
