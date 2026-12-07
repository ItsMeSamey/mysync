#[cfg(target_os = "linux")]
#[test]
fn files_selector_rechecks_shared_availability_without_displacing_sync() {
    use features::shared_folders as sf;
    const SYNC: &str = "files-pane-sync";
    const SHARED: &str = "files-pane-shared";

    fn shared_intent(h: &mut Harness, state: &State) -> Message {
        h.focus(state, SHARED);
        let [message]: [Message; 1] = h.key(state, key::Named::Enter).try_into()
            .expect("one Shared folders activation");
        assert!(matches!(message, Message::FilesPaneChanged(FilesPane::SharedFolders)));
        message
    }

    let mut state = files_render_state(features::files::RenderFixture::Empty, ThemeMode::Light);
    let shared = sf::State::new(sf::Projection {
        scope: sf::Scope {
            controller: iced_winit::accessibility::OpaqueId::new(),
            account_id: state.public_key.clone(),
            generation: state.feature_generation,
        },
        revision: 1,
        catalog: sf::CatalogState::Ready,
        own: vec![], available: vec![], addition_recovery: vec![], pending_notifications: 0,
        choose_available: true, refresh_available: true, screen: sf::Screen::Overview,
    });
    let shared_body = shared.body_id();
    state.shared_folders_fixture = Some(shared);

    let mut h = Harness::with_bundled_font(Size::new(759.0, 720.0));
    let [compact, regular] = [(759.0, 8.0), (760.0, 16.0)].map(|(width, gap)| {
        h.size.width = width;
        let probe = h.inspect(&state);
        let sync = unified_control(&probe, SYNC);
        unified_label_in_control(&probe, "Folder sync", sync);
        // Use the bottom of the actual last line, not a presumed wrap count.
        let bottom = [SYNC, "files-pane-send", "files-pane-apps", SHARED].map(|id| {
            let b = unified_control(&probe, id);
            unified_visible(b, Rectangle::with_size(h.size), id);
            b.y + b.height
        }).into_iter().fold(0.0, f32::max);
        let toolbar = unified_control(&probe, &files_render_id("refresh"));
        let measured = toolbar.y - bottom;
        assert!((measured - gap).abs() <= 0.5, "Files body gap at {width}: {measured}");
        sync
    });
    assert!((regular.height - compact.height - 6.0).abs() <= 0.5);
    assert!((regular.width - compact.width - 4.0).abs() <= 0.5);

    let queued = shared_intent(&mut h, &state);
    h.focus(&state, SYNC);
    let fixture = state.shared_folders_fixture.take();
    let absent = h.inspect(&state);
    assert!(!absent.has(SHARED) && absent.has(&files_render_id("refresh")));
    assert_eq!(absent.focused, [Id::new(SYNC)]);
    assert_eq!(update(&mut state, queued).units(), 0);
    assert_eq!(state.files_pane, FilesPane::FolderSync);

    state.shared_folders_fixture = fixture;
    assert_eq!(h.inspect(&state).focused, [Id::new(SYNC)]);
    let fresh = shared_intent(&mut h, &state);
    h.focus(&state, SYNC); // Only the delivered selection should move focus back.
    h.dispatch(&mut state, fresh);
    assert_eq!(state.files_pane, FilesPane::SharedFolders);
    let opened = h.inspect(&state);
    assert_eq!(opened.focused, [Id::new(SHARED)]);
    assert!(opened.scrolls.iter().any(|s| s.0 == shared_body));
    assert!(!opened.scrolls.iter().any(|s| s.0 == Id::new("files-content")));
    assert!(state.shared_folders_fixture_intents.is_empty());
    assert!(state.service_runtime.is_none() && state.swarm.is_none());
}

#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
#[test]
fn internet_review_revokes_a_held_tunnels_press_but_allows_a_fresh_click() {
    use features::network_vpn as vpn;

    const TUNNELS: &str = "network-pane-tunnels";
    const INTERNET: &str = "network-pane-internet";
    let mut state = unified_home_state(ThemeMode::Light);
    state.tab = Tab::Tunnels;
    state.network_pane = NetworkPane::Internet;
    let mut h = Harness::with_bundled_font(Size::new(520.0, 480.0));
    h.settle(&mut state);
    let point = unified_control(&h.inspect(&state), TUNNELS).center();
    let pointer = |h: &mut Harness, state: &State, event| {
        h.with_ui(state, |ui, renderer| {
            let mut messages = Vec::new();
            let pressed = matches!(event, mouse::Event::ButtonPressed(_));
            let (_, statuses) = ui.update(
                &[iced::Event::Mouse(event)], mouse::Cursor::Available(point),
                renderer, &mut iced::advanced::clipboard::Null, &mut messages,
            );
            if pressed {
                assert_eq!(statuses, [iced::event::Status::Captured]);
            }
            messages
        })
    };
    let down = mouse::Event::ButtonPressed(mouse::Button::Left);
    let up = mouse::Event::ButtonReleased(mouse::Button::Left);
    assert!(pointer(&mut h, &state, down.clone()).is_empty());
    assert_eq!(h.inspect(&state).focused, [Id::new(TUNNELS)]);

    // Mount the existing host-review presentation; it has no VPN engine.
    state.network_vpn = vpn::review_render_fixture();
    let review = h.inspect(&state);
    for (id, label) in [(TUNNELS, "Tunnels"), (INTERNET, "Internet")] {
        assert!(review.texts.iter().any(|(text, _)| text == label));
        assert!(!review.has(id), "{label} must leave focus traversal during review");
    }
    h.focus(&state, "centeral-vpn:11:review-cancel");
    let [cancel]: [Message; 1] = h.key(&state, key::Named::Enter).try_into().unwrap();
    assert!(matches!(cancel, Message::NetworkVpn(vpn::Message::Action {
        action: vpn::Action::CancelReview, ..
    })));
    h.dispatch(&mut state, cancel);
    assert!(!vpn::review_open(&state.network_vpn));
    assert_eq!(state.network_pane, NetworkPane::Internet);

    // Release over the now-enabled selector, then click the very same point.
    assert!(unified_control(&h.inspect(&state), TUNNELS).contains(point));
    assert!(pointer(&mut h, &state, up.clone()).is_empty());
    assert!(pointer(&mut h, &state, down).is_empty());
    let [fresh]: [Message; 1] = pointer(&mut h, &state, up).try_into().unwrap();
    assert!(matches!(fresh, Message::NetworkPaneChanged(NetworkPane::Tunnels)));
    h.dispatch(&mut state, fresh);
    assert_eq!(state.network_pane, NetworkPane::Tunnels);
    assert!(h.inspect(&state).texts.iter().any(|(text, _)|
        text == "Publish a local service or open a shared port."
    ));
}
