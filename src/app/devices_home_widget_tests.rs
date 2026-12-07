// All input below is fed into the retained, normal Dashboard view. No provider,
// clipboard or device callback is invoked.
#[test]
fn devices_home_replacement_does_not_inherit_a_press_or_a_queued_binding() {
    use iced_winit::accessibility::SemanticRoleControl;

    fn described(h: &mut Harness, state: &State, id: &str) -> (String, bool, bool) {
        struct Read(Id, Option<(String, bool, bool)>);
        impl Operation for Read {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn custom(&mut self, id: Option<&Id>, _: Rectangle, data: &mut dyn std::any::Any) {
                if id == Some(&self.0) && let Some(info) = data.downcast_ref::<SemanticRoleControl>() {
                    let c = &info.control;
                    assert!(self.1.replace((c.label.to_string(), c.enabled, c.activate.is_some())).is_none());
                }
            }
        }
        h.with_ui(state, |ui, renderer| {
            let mut read = Read(Id::from(id.to_owned()), None);
            ui.operate(renderer, &mut read);
            read.1.expect("one semantic row")
        })
    }
    fn pointer(h: &mut Harness, state: &State, point: iced::Point, events: &[mouse::Event])
        -> (Vec<Message>, Vec<iced::event::Status>) {
        h.with_ui(state, |ui, renderer| {
            let mut messages = Vec::new();
            let mut input = vec![iced::Event::Mouse(mouse::Event::CursorMoved { position: point })];
            input.extend(events.iter().cloned().map(iced::Event::Mouse));
            let (_, statuses) = ui.update(&input, mouse::Cursor::Available(point), renderer,
                &mut iced::advanced::clipboard::Null, &mut messages);
            (messages, statuses)
        })
    }
    fn row_rect(probe: &Probe, id: &str) -> Rectangle {
        let raw = unified_control(probe, id);
        let (_, viewport, _, off) = probe.scrolls.iter().find(|r| r.0 == Id::new("dashboard-page")).unwrap();
        let rect = Rectangle { x: raw.x - off.x, y: raw.y - off.y, ..raw };
        unified_visible(rect, *viewport, id);
        rect
    }
    fn assert_inert(state: &mut State, message: Message) {
        assert_eq!(update(state, message).units(), 0);
        assert!(state.device_inspection.is_none() && state.modal.is_none() && state.pending_operation.is_none());
    }

    let mut state = compact_devices_density_fixture(ThemeMode::Light);
    state.snapshot.devices.truncate(2);
    for d in &mut state.snapshot.devices { d.name = "Shared caption".into(); }
    let b = device_details_binding(&state, &state.snapshot.devices[1]);
    let bid = device_details_launcher_id(&b);
    let mut h = Harness::with_bundled_font(Size::new(1104.0, 800.0));
    h.settle(&mut state);
    h.focus(&state, &bid);
    let [queued]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().expect("one Details");
    assert!(matches!(&queued, Message::OpenModal(Modal::DeviceDetails(v)) if v == &b));
    let (label, enabled, actionable) = described(&mut h, &state, &bid);
    assert!(label.contains(&b.device_id) && enabled && actionable);
    let point = row_rect(&h.inspect(&state), &bid).center();
    let down = mouse::Event::ButtonPressed(mouse::Button::Left);
    let up = mouse::Event::ButtonReleased(mouse::Button::Left);
    let (messages, statuses) = pointer(&mut h, &state, point, std::slice::from_ref(&down));
    assert!(messages.is_empty());
    assert_eq!(statuses.last(), Some(&iced::event::Status::Captured));

    state.snapshot.devices[1].id = "44".repeat(32);
    let c = device_details_binding(&state, &state.snapshot.devices[1]);
    let cid = device_details_launcher_id(&c);
    let replaced = h.inspect(&state);
    assert!(!replaced.has(&bid) && !replaced.focused.contains(&Id::from(cid.clone())));
    assert!(row_rect(&replaced, &cid).contains(point), "release is inside the actual replacement");
    let (label, enabled, actionable) = described(&mut h, &state, &cid);
    assert!(label.contains(&c.device_id) && !label.contains(&b.device_id) && enabled && actionable);
    assert!(pointer(&mut h, &state, point, std::slice::from_ref(&up)).0.is_empty());
    assert_inert(&mut state, queued);
    let [fresh]: [Message; 1] = pointer(&mut h, &state, point, &[down, up]).0.try_into()
        .expect("fresh click on replacement fires once");
    assert!(matches!(&fresh, Message::OpenModal(Modal::DeviceDetails(v)) if v == &c));

    let request = SnapshotRequest { id: 42, generation: state.snapshot_generation,
        public_key: state.public_key.clone(), base_path: state.base_path.clone() };
    state.snapshot_request = Some(request.clone());
    h.dispatch(&mut state, Message::SnapshotLoaded { request, result: Err("fixture refresh failed".into()) });
    assert!(h.inspect(&state).texts.iter().any(|(t, _)| t == "2 devices"));
    assert_eq!(described(&mut h, &state, &cid), (label.clone(), false, false));
    assert_inert(&mut state, fresh.clone());
    state.snapshot_error = None;
    let mut ambiguous = state.snapshot.devices[1].clone();
    ambiguous.revoked = true;
    state.snapshot.devices.push(ambiguous);
    assert_eq!(described(&mut h, &state, &cid), (label, false, false));
    assert_inert(&mut state, fresh.clone());
    state.snapshot.devices.pop();
    state.feature_generation += 1;
    let now = device_details_binding(&state, &state.snapshot.devices[1]);
    assert_ne!(c, now);
    assert_inert(&mut state, fresh);
    h.focus(&state, &device_details_launcher_id(&now));
    assert!(matches!(h.key(&state, key::Named::Enter).as_slice(),
        [Message::OpenModal(Modal::DeviceDetails(v))] if v == &now));
    assert!(device_browser_binding(&state).is_none());
}

#[test]
fn devices_home_breakpoint_uses_page_width_and_footer_scrolls_with_the_rows() {
    let mut state = compact_devices_density_fixture(ThemeMode::Dark);
    let template = state.snapshot.devices[1].clone();
    for i in 0..16 {
        let mut peer = template.clone();
        peer.id = format!("other-{i}"); peer.name = format!("Peer {i}");
        state.snapshot.devices.push(peer);
    }
    let launch = device_details_launcher_id(&device_details_binding(&state, &state.snapshot.devices[0]));
    let mut h = Harness::with_bundled_font(Size::new(1103.0, 640.0));
    h.settle(&mut state); h.focus(&state, &launch);
    for inner in [839.0, 840.0] {
        h.size.width = inner + DESKTOP_SIDEBAR_WIDTH + 2.0 * f32::from(DESKTOP_WORKSPACE_PADDING);
        let width = h.size.width;
        h.dispatch(&mut state, Message::Resized(width));
        let probe = h.inspect(&state);
        let mut pages = probe.scrolls.iter().filter(|r| r.0 == Id::new("dashboard-page"));
        let (_, viewport, content, _) = pages.next().unwrap();
        assert!(pages.next().is_none());
        assert!((viewport.width - inner).abs() < 0.5 && content.height > viewport.height + 96.0);
        assert_eq!(probe.focused, [Id::from(launch.clone())]);
        let access = unified_control(&probe, "overview-manage-people");
        let status = probe.texts.iter().find(|(t, _)| t.starts_with("Sharing:")).unwrap().1;
        if inner < HOME_GRID_WIDTH {
            assert!(status.x < access.x, "compact summary precedes its link");
        } else {
            assert!((status.x - access.x - 184.0 - 12.0).abs() < 1.0);
        }
    }
    // Scrollable::operate reports its translation and then traverses ONLY its content.
    // Record the stack on each focusable visit: a fixed footer (outside the named
    // scroller) must fail even if its raw layout happens to be at the expected Y.
    fn screen_positions(h: &mut Harness, state: &State) -> ([f32; 3], Rectangle, f32) {
        const FOOTER: [&str; 3] = ["overview-manage-people", "workspace-open-Files", "overview-network"];
        #[derive(Default)]
        struct Positions {
            next: Option<(Option<Id>, Vector)>,
            stack: Vec<(Option<Id>, Vector)>,
            footer: [Option<f32>; 3],
            rail: Option<Rectangle>,
            page_y: Option<f32>,
        }
        impl Operation for Positions {
            fn scrollable(&mut self, id: Option<&Id>, _: Rectangle, _: Rectangle, offset: Vector,
                          _: &mut dyn iced::advanced::widget::operation::Scrollable) {
                if id == Some(&Id::new("dashboard-page")) {
                    assert!(self.page_y.replace(offset.y).is_none(), "one named page");
                }
                assert!(self.next.replace((id.cloned(), offset)).is_none());
            }
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                if let Some(scroll) = self.next.take() {
                    self.stack.push(scroll);
                    visit(self);
                    self.stack.pop();
                } else {
                    visit(self);
                }
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                for (index, name) in FOOTER.iter().enumerate() {
                    if id == Some(&Id::new(*name)) {
                        let [(Some(ancestor), offset)] = self.stack.as_slice() else {
                            panic!("footer link {name} must have exactly one scroll ancestor");
                        };
                        assert_eq!(ancestor, &Id::new("dashboard-page"));
                        assert!(self.footer[index].replace(bounds.y - offset.y).is_none());
                    }
                }
                if id == Some(&Id::new("centeral-control-5:Overview")) {
                    assert!(self.stack.is_empty(), "wide rail is outside scrolling content");
                    assert!(self.rail.replace(bounds).is_none());
                }
            }
        }
        h.with_ui(state, |ui, renderer| {
            let mut geometry = Positions::default();
            ui.operate(renderer, &mut geometry);
            assert!(geometry.next.is_none() && geometry.stack.is_empty());
            (geometry.footer.map(|y| y.expect("mounted footer link")),
             geometry.rail.expect("mounted wide rail"), geometry.page_y.expect("mounted page"))
        })
    }
    let (before, rail, y) = screen_positions(&mut h, &state);
    h.apply(&state, iced::advanced::widget::operate(
        iced::advanced::widget::operation::scrollable::scroll_to(
            Id::new("dashboard-page"), scrollable::AbsoluteOffset { x: None, y: Some(y + 96.0) },
        ),
    ));
    let (after, fixed, end_y) = screen_positions(&mut h, &state);
    let dy = end_y - y;
    assert!(dy > 90.0);
    for (from, to) in before.into_iter().zip(after) {
        assert!((from - to - dy).abs() < 0.5, "each actual page link moves with its scroll ancestor");
    }
    assert_eq!(fixed, rail);
    assert_eq!(h.inspect(&state).focused, [Id::from(launch)]);
    h.dispatch(&mut state, Message::DeviceSearchChanged("   ".into()));
    assert!(h.inspect(&state).has("devices-search-clear"));
    h.focus(&state, "devices-search-clear");
    let [clear]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().unwrap();
    assert!(matches!(clear, Message::ClearDeviceSearch));
    h.dispatch(&mut state, clear);
    assert!(state.device_search.is_empty());
    assert_eq!(h.inspect(&state).focused, [Id::new("devices-search")]);
    h.dispatch(&mut state, Message::DeviceSearchChanged("never-match-this".into()));
    let filtered = h.inspect(&state);
    assert!(filtered.texts.iter().any(|(t, _)| t == "No matching devices"));
    state.snapshot.devices.clear();
    assert!(h.inspect(&state).texts.iter().any(|(t, _)| t == "Bring your devices together"));
}

// Query-hidden rows never enter the widget tree but still participate in identity.
#[test]
fn device_row_actions_use_all_ids_and_recheck_the_live_switch() {
    use iced_winit::accessibility::SemanticRoleControl;

    fn rows(h: &mut Harness, s: &State) -> Vec<(usize, bool)> {
        struct Read([Id; 3], Vec<(usize, bool)>);
        impl Operation for Read {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
            fn custom(&mut self, id: Option<&Id>, _: Rectangle, data: &mut dyn std::any::Any) {
                if let Some(i) = self.0.iter().position(|wanted| Some(wanted) == id)
                    && let Some(row) = data.downcast_ref::<SemanticRoleControl>()
                {
                    assert_eq!(row.control.enabled, row.control.activate.is_some());
                    self.1.push((i, row.control.enabled));
                }
            }
        }
        let ids = std::array::from_fn(|i| Id::from(device_details_launcher_id(
            &device_details_binding(s, &s.snapshot.devices[i]),
        )));
        h.with_ui(s, |ui, renderer| {
            let mut read = Read(ids, Vec::new());
            ui.operate(renderer, &mut read);
            read.1
        })
    }
    fn enter(h: &mut Harness, s: &State, binding: &DeviceDetailsBinding) -> Message {
        h.focus(s, &device_details_launcher_id(binding));
        let [message]: [Message; 1] = h.key(s, key::Named::Enter).try_into().expect("one activation");
        message
    }

    let mut state = compact_devices_density_fixture(ThemeMode::Light);
    for d in &mut state.snapshot.devices {
        d.name = "Needle pair".into();
        d.revoked = false;
    }
    state.snapshot.devices[0].name = "Needle origin".into();
    let from = device_details_binding(&state, &state.snapshot.devices[0]);
    let to = device_details_binding(&state, &state.snapshot.devices[1]);
    let mut twin = state.snapshot.devices[1].clone();
    twin.name = "Other caption".into();
    twin.revoked = true;
    state.snapshot.devices.push(twin);
    state.device_search = "  nEEdLe  ".into();
    let mut h = Harness::with_bundled_font(Size::new(1280.0, 720.0));
    h.settle(&mut state);
    h.dispatch(&mut state, Message::Resized(1280.0));

    // Normal Overview: even one visible nonrevoked occurrence is not a unique ID.
    let target_blocked = [(0, true), (1, false), (2, true)];
    let eligible = [(0, true), (1, true), (2, true)];
    let blocked = [(0, false), (1, false), (2, false)];
    assert_eq!(rows(&mut h, &state), target_blocked);
    state.snapshot_error = Some("cached overview".into());
    assert_eq!(rows(&mut h, &state), blocked);
    state.snapshot_error = None;
    let open = enter(&mut h, &state, &from);
    assert!(matches!(&open, Message::OpenModal(Modal::DeviceDetails(b)) if b == &from));
    h.dispatch(&mut state, open);
    assert_eq!(state.device_inspection.as_ref(), Some(&from));
    assert_eq!(rows(&mut h, &state), target_blocked);

    // Nonrevoked, invisible by query only. Neither caption nor position is identity.
    let twin = state.snapshot.devices.last_mut().unwrap();
    twin.revoked = false;
    assert_eq!(rows(&mut h, &state), target_blocked);
    state.snapshot.devices.last_mut().unwrap().id = from.device_id.clone();
    assert_eq!(rows(&mut h, &state), blocked, "ambiguous source blocks even unrelated peers");
    let mut twin = state.snapshot.devices.pop().unwrap();
    assert_eq!(rows(&mut h, &state), eligible);
    assert!(matches!(enter(&mut h, &state, &from),
        Message::SwitchDeviceDetails { from: a, to: b } if a == from && b == from));
    let queued = enter(&mut h, &state, &to);
    assert!(matches!(&queued, Message::SwitchDeviceDetails { from: a, to: b } if a == &from && b == &to));

    state.modal_error = Some("keep on refusal".into());
    twin.id = to.device_id.clone();
    twin.revoked = true;
    state.snapshot.devices.push(twin);
    assert_eq!(update(&mut state, queued.clone()).units(), 0);
    state.snapshot.devices.pop();

    state.device_search = "pair".into();
    assert_eq!(rows(&mut h, &state), [(1, false), (2, false)], "source no longer visible");
    assert_eq!(update(&mut state, queued.clone()).units(), 0);
    state.device_search = "needle".into();
    state.snapshot_error = Some("cached, not authoritative".into());
    assert_eq!(rows(&mut h, &state), blocked);
    assert_eq!(update(&mut state, queued.clone()).units(), 0);
    state.snapshot_error = None;
    state.feature_generation += 1;
    assert_eq!(rows(&mut h, &state), blocked, "retained inspector has the old generation");
    assert_eq!(update(&mut state, queued.clone()).units(), 0);
    assert_eq!(state.device_inspection.as_ref(), Some(&from));
    assert_eq!(state.modal_error.as_deref(), Some("keep on refusal"));

    // Install a current inspector through the ordinary open path, not by reviving
    // the old generation. The saved switch remains stale even with the same ids.
    h.dispatch(&mut state, Message::CloseModal);
    let current_from = device_details_binding(&state, &state.snapshot.devices[0]);
    let current_to = device_details_binding(&state, &state.snapshot.devices[1]);
    let reopen = enter(&mut h, &state, &current_from);
    h.dispatch(&mut state, reopen);
    assert_eq!(rows(&mut h, &state), eligible);
    assert_eq!(update(&mut state, queued).units(), 0);
    assert_eq!(state.device_inspection.as_ref(), Some(&current_from));
    let fresh = enter(&mut h, &state, &current_to);
    assert!(matches!(&fresh, Message::SwitchDeviceDetails { from: a, to: b }
        if a == &current_from && b == &current_to));
    h.dispatch(&mut state, fresh);
    assert_eq!(state.device_inspection.as_ref(), Some(&current_to));
    assert_eq!(h.inspect(&state).focused, [Id::from(device_details_copy_id(&current_to))]);
}

#[test]
fn device_row_id_summary_visits_each_record_once_not_per_lookup() {
    let mut s = compact_devices_density_fixture(ThemeMode::Dark);
    let mut twin = s.snapshot.devices[1].clone();
    twin.revoked = true;
    s.snapshot.devices.push(twin);
    let mut visits = 0;
    let visible: Vec<_> = s.snapshot.devices.iter().filter(|d| !d.revoked).collect();
    let ids = DeviceRowIdentities::new(&visible, s.snapshot.devices.iter().inspect(|_| visits += 1));
    for d in &s.snapshot.devices {
        assert_eq!(ids.allows(&d.id), d.id == s.snapshot.devices[0].id);
    }
    assert_eq!(visits, s.snapshot.devices.len());
}

#[test]
fn device_row_id_summary_storage_tracks_visible_keys_not_hidden_inventory() {
    fn select<'a>(inventory: &'a [DeviceRecord], query: &str) -> Vec<&'a DeviceRecord> {
        inventory.iter().filter(|d| !d.revoked && device_matches_query(d, query)).collect()
    }
    let mut state = compact_devices_density_fixture(ThemeMode::Dark);
    let inventory = &mut state.snapshot.devices;
    let peer = inventory[1].clone();
    let sparse_capacity = {
        let ids = DeviceRowIdentities::new(&[&inventory[1]], inventory.iter());
        assert!(ids.allows(&peer.id));
        ids.0.capacity()
    };

    const HIDDEN: usize = 512;
    for i in 0..HIDDEN {
        let mut unrelated = peer.clone();
        unrelated.id = format!("hidden-{i}");
        unrelated.name = "Unrelated".into();
        inventory.push(unrelated);
    }
    inventory.push(inventory.last().unwrap().clone()); // duplicate visible only in the broad case
    let repeated = inventory.last().unwrap().id.clone();
    let mut twin = peer.clone();
    twin.revoked = true;
    inventory.insert(0, twin); // revoked occurrence before its visible live namesake

    let sparse = select(inventory, "living room");
    assert_eq!(sparse.len(), 1);
    assert_eq!(sparse[0].id, peer.id);
    let mut visits = 0;
    let ids = DeviceRowIdentities::new(&sparse, inventory.iter().inspect(|_| visits += 1));
    assert_eq!(visits, inventory.len());
    assert_eq!(ids.0.len(), 1);
    assert_eq!(ids.0.capacity(), sparse_capacity, "hidden IDs must not size the table");
    assert!(!ids.allows(&peer.id), "the hidden twin still poisons this sole candidate");

    let broad = select(inventory, "");
    assert_eq!(broad.len(), HIDDEN + 3);
    let mut visits = 0;
    let ids = DeviceRowIdentities::new(&broad, inventory.iter().inspect(|_| visits += 1));
    assert_eq!(visits, inventory.len());
    assert_eq!(ids.0.len(), HIDDEN + 2);
    for row in broad {
        assert_eq!(ids.allows(&row.id), row.id != peer.id && row.id != repeated);
    }
}
