        #[cfg(target_os = "linux")]
        #[test]
        fn shared_folders_private_widgets_keep_original_context_and_truthful_lifecycle() {
            shared_folders_widget_scenarios(SharedFoldersScenario::Full);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn shared_folders_incomplete_announcement_keeps_live_actions() {
            shared_folders_widget_scenarios(SharedFoldersScenario::Announcement);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn shared_folders_saved_recovery_inspection_is_read_only_and_reachable() {
            shared_folders_widget_scenarios(SharedFoldersScenario::Inspection);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn shared_folders_mounted_overview_preserves_card_authority_and_layout() {
            shared_folders_widget_scenarios(SharedFoldersScenario::Overview);
        }

        #[cfg(target_os = "linux")]
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SharedFoldersScenario {
            Full,
            Announcement,
            Inspection,
            Overview,
        }

        #[cfg(target_os = "linux")]
        fn shared_folders_widget_scenarios(scenario: SharedFoldersScenario) {
            if scenario == SharedFoldersScenario::Full { shared_folders_app::assert_retained_recovery_release_contract(); }
            use features::shared_folders as sf;
            use centeral_sdk::live_folder::FolderEntry;
            use centeral_sdk::protocol::{ConnectionStatus, GroupMember, GroupRecord, GroupRole, ResourceKey};
            use centeral_sdk::live_folder_policy::{FolderEffectiveRights, FolderGrant, FolderPolicy, FolderPrincipal, FolderRights};
            use iced_winit::accessibility::{OpaqueId, SemanticGroup, SemanticGroupEnd, SemanticRoleControl, SemanticText, TextRole};

            // Component renderer for three captures; the active-copy flow below mounts the actual Files root.
            fn render(state: &State) -> Element<'_, Message> {
                let fixture = state.shared_folders_fixture.as_ref().unwrap();
                keyboard::navigation(fixture.keyboard_focus_scope(),
                    container(sf::view(fixture,
                        &state.accessibility, |target| Some(semantics::Target::SharedFoldersFixture(target)))
                        .map(Message::SharedFoldersFixture))
                        .padding(12).width(Length::Fill).height(Length::Fill))
            }
            fn render_unbound(state: &State) -> Element<'_, Message> {
                let fixture = state.shared_folders_fixture.as_ref().unwrap();
                keyboard::navigation(fixture.keyboard_focus_scope(),
                    container(sf::view(fixture,
                        &state.accessibility, |_| None).map(Message::SharedFoldersFixture))
                        .padding(12).width(Length::Fill).height(Length::Fill))
            }
            fn render_cleanup(state: &State) -> Element<'_, Message> {
                container(super::view_feature_cleanup(state))
                    .padding(12).width(Length::Fill).height(Length::Fill).into()
            }
            fn key(name: &str, device: &str) -> sf::ShareKey {
                sf::ShareKey {
                    export_id: name.into(), revision: 7, account_id: "a".repeat(64),
                    device_id: device.repeat(64), app_id: "org.example.folder-fixture".into(),
                    resource: ResourceKey { app_id: "org.example.folder-fixture".into(),
                        resource_id: format!("folder/{name}") }, public_key: "e".repeat(64),
                }
            }
            fn access(prospective: bool, detailed: bool) -> sf::AccessSummary {
                let read = FolderRights { read: true, write: false };
                let write = FolderRights { read: true, write: true };
                let none = FolderRights { read: false, write: false };
                let mut accounts = vec![sf::AccessAccount {
                    rights: FolderEffectiveRights { account: "a".repeat(64), resource_rights: write,
                        sources: Vec::new(), requested: write, effective: read },
                    display_name: None, is_local: true, status: None,
                }];
                let mut groups = Vec::new();
                if detailed {
                    // Same visible name and colliding short IDs; connectivity and requested write
                    // rights deliberately differ from the actual effective folder permission.
                    for (account, effective, status) in [
                        ("d".repeat(64), read, ConnectionStatus::PendingIncoming),
                        (format!("{}f{}", "d".repeat(16), "d".repeat(47)), none, ConnectionStatus::Connected),
                    ] {
                        accounts.push(sf::AccessAccount {
                            rights: FolderEffectiveRights { account, resource_rights: write,
                                sources: vec![FolderGrant { principal: FolderPrincipal::Group {
                                    group_id: "fixture-family".into() }, rights: write }],
                                requested: write, effective },
                            display_name: Some("Alex".into()), is_local: false, status: Some(status),
                        });
                    }
                    groups.push(GroupRecord { id: "fixture-family".into(), name: "Family".into(),
                        members: accounts.iter().map(|account| GroupMember {
                            public_key: account.rights.account.clone(), role: GroupRole::Member }).collect(),
                        resources: vec![ResourceKey { app_id: "org.example.folder-fixture".into(),
                            resource_id: "folder/selected-review".into() }], created_at: 1 });
                }
                sf::AccessSummary::Current(sf::AccessSnapshot { prospective, policy_revision: 11,
                    accounts, groups,
                    linked_devices: vec![sf::AccessDevice { id: "c".repeat(64), name: "Studio laptop".into() }],
                })
            }
            fn tab_to_additions(harness: &mut Harness, state: &State, control: &sf::Control, in_body: bool) {
                let available = observe_view(harness, state).controls.iter().filter(|entry| entry.2).count();
                for _ in 0..=available {
                    if harness.inspect(state).focused == [id(state, control)] { break; }
                    assert!(harness.key(state, key::Named::Tab).is_empty(), "Tab visits the actual additions controls only");
                }
                assert_focus(harness, state, control, in_body);
            }
            fn additions_audience(share: &sf::ShareKey, policy: &FolderPolicy) -> sf::AdditionsAudience {
                use centeral_sdk::live_folder_policy::{FolderPolicyAccount, FolderPolicyMode,
                    FolderPolicyScope, FolderPolicyState, FolderPolicyTarget};
                let read = FolderRights { read: true, write: false };
                let write = FolderRights { read: true, write: true };
                let local = FolderPrincipal::Account { account: share.account_id.clone() };
                let source = policy.grants.iter().find(|grant| grant.principal == local).unwrap().clone();
                let requested = FolderRights { read: policy.ceiling.read && source.rights.read,
                    write: policy.ceiling.write && source.rights.write };
                let state = FolderPolicyState {
                    scope: FolderPolicyScope { target: FolderPolicyTarget {
                        provider_instance: "widget-provider".into(), export_id: share.export_id.clone(),
                        export_revision: share.revision }, account: share.account_id.clone(),
                        device: share.device_id.clone(), resource: share.resource.clone(),
                        public_key: share.public_key.clone(), root_binding: "9".repeat(64) },
                    revision: 12, mode: FolderPolicyMode::Explicit, policy: Some(policy.clone()),
                    write_supported: false,
                    audience: vec![FolderEffectiveRights { account: share.account_id.clone(),
                        resource_rights: write, sources: vec![source], requested, effective: read }],
                    accounts: vec![FolderPolicyAccount { account: share.account_id.clone(),
                        display_name: None, status: None, is_local: true }], groups: Vec::new(),
                };
                state.validate().expect("the additions fixture uses an actual valid policy snapshot");
                sf::AdditionsAudience { policy: state, linked_devices: vec![sf::AccessDevice {
                    id: share.device_id.clone(), name: "Home laptop".into() }],
                    prospective: true, current: true, armed: false, new_file_only: true,
                    accounts: vec![sf::AdditionsAccount { account: share.account_id.clone(), can_add_new_files: true }],
                    limits: sf::AdditionsLimits { max_file_bytes: 8 * 1024 * 1024,
                        max_receiving_bytes: 32 * 1024 * 1024 } }
            }
            fn assert_collapsed_access(harness: &mut Harness, state: &State, summary: &sf::AccessSummary) {
                let sf::AccessSummary::Current(snapshot) = summary else { panic!("current typed fixture"); };
                let probe = harness.inspect(state);
                let view = observe_view(harness, state);
                // Scope this assertion to the typed own-card or Review; unrelated Available
                // cards have their own identity contract and are not changed by this patch.
                let projection = state.shared_folders_fixture.as_ref().unwrap().projection();
                let own_bounds = if matches!(projection.screen, sf::Screen::Overview) {
                    Some(view.groups.iter().find(|(label, _)| label == "Project photos. Read-only.").unwrap().1)
                } else { None };
                let within = |bounds: Rectangle| own_bounds.is_none_or(|area|
                    bounds.x >= area.x - 0.5 && bounds.y >= area.y - 0.5
                        && bounds.x + bounds.width <= area.x + area.width + 0.5
                        && bounds.y + bounds.height <= area.y + area.height + 0.5);
                for exact in snapshot.accounts.iter().map(|account| &account.rights.account)
                    .chain(snapshot.linked_devices.iter().map(|device| &device.id)) {
                    assert!(!probe.texts.iter().any(|(text, bounds)| within(*bounds) && text.contains(exact))
                        && !view.controls.iter().any(|entry| within(entry.5) && entry.1.contains(exact))
                        && !view.groups.iter().any(|entry| within(entry.1) && entry.0.contains(exact)),
                        "collapsed access omits raw identities from rendered and semantic descendants");
                }
                assert!(!probe.texts.iter().any(|(text, _)| text.starts_with("Grant source")
                    || text.starts_with("Resource group:") || text.starts_with("Member account:")));
            }
            type ControlObservation = (Id, String, bool, bool, Option<bool>, Rectangle,
                Option<bool>, iced_winit::accessibility::ControlRole);
            #[derive(Default)]
            struct ViewProbe {
                body_id: Option<Id>,
                groups: Vec<(String, Rectangle)>,
                semantic_texts: Vec<(String, TextRole, bool)>,
                group_identities: Vec<(String, OpaqueId)>,
                group_stack: Vec<OpaqueId>,
                group_texts: Vec<(OpaqueId, String, Rectangle)>,
                group_controls: Vec<(OpaqueId, Id)>,
                scrolls: Vec<(Rectangle, Rectangle, Vector)>,
                controls: Vec<ControlObservation>,
            }
            impl Operation for ViewProbe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) { visit(self); }
                fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                    if let Some(group) = self.group_stack.last() {
                        self.group_texts.push((*group, text.to_owned(), bounds));
                    }
                }
                fn scrollable(&mut self, id: Option<&Id>, bounds: Rectangle, content: Rectangle,
                    offset: Vector, _: &mut dyn iced::advanced::widget::operation::Scrollable) {
                    if id == self.body_id.as_ref() { self.scrolls.push((bounds, content, offset)); }
                }
                fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, value: &mut dyn std::any::Any) {
                    if let (Some(id), Some(control)) = (id, value.downcast_ref::<SemanticRoleControl>()) {
                        self.controls.push((id.clone(), control.control.label.clone(),
                            control.control.enabled, control.control.focused, control.expanded, bounds, control.toggled, control.role));
                        if let Some(group) = self.group_stack.last() {
                            self.group_controls.push((*group, id.clone()));
                        }
                    }
                    if let Some(text) = value.downcast_ref::<SemanticText>() {
                        self.semantic_texts.push((text.value.clone(), text.role, text.announce));
                    }
                    if let Some(group) = value.downcast_ref::<SemanticGroup>() {
                        self.groups.push((group.label.clone(), bounds));
                        self.group_identities.push((group.label.clone(), group.identity));
                        self.group_stack.push(group.identity);
                    }
                    if let Some(end) = value.downcast_ref::<SemanticGroupEnd>() {
                        assert_eq!(self.group_stack.pop(), Some(end.identity),
                            "semantic descendants end at their actual owning group");
                    }
                }
            }
            fn observe_view(harness: &mut Harness, state: &State) -> ViewProbe {
                harness.with_ui(state, |ui, renderer| {
                    let mut probe = ViewProbe {
                        body_id: Some(state.shared_folders_fixture.as_ref().unwrap().body_id()),
                        ..ViewProbe::default()
                    };
                    ui.operate(renderer, &mut probe);
                    assert!(probe.group_stack.is_empty(), "all observed groups ended");
                    assert_eq!(probe.scrolls.len(), 1, "the exact Shared folders body, including in the real root");
                    probe
                })
            }
            fn id(state: &State, control: &sf::Control) -> Id {
                state.shared_folders_fixture.as_ref().unwrap().id(control)
            }
            fn focus(harness: &mut Harness, state: &State, control: &sf::Control) {
                harness.apply(state, keyboard::focus(id(state, control)));
                assert_eq!(harness.inspect(state).focused, [id(state, control)]);
            }
            #[track_caller]
            fn assert_focus(harness: &mut Harness, state: &State, control: &sf::Control, in_body: bool) {
                let expected = id(state, control);
                let probe = harness.inspect(state);
                assert_eq!(probe.focused.as_slice(), std::slice::from_ref(&expected));
                let raw = probe.control_bounds.iter().find(|entry| entry.0 == expected).unwrap().1;
                let view = observe_view(harness, state);
                let record = view.controls.iter().find(|entry| entry.0 == expected).unwrap();
                assert!(record.2 && record.3, "focused action is also semantically enabled/focused");
                let (viewport, _, offset) = view.scrolls[0];
                let visible = if in_body { Rectangle { x: raw.x - offset.x, y: raw.y - offset.y, ..raw } }
                    else { raw };
                unified_visible(visible, if in_body { viewport } else { Rectangle::with_size(harness.size) },
                    "complete actual focused Shared folders action");
            }
            fn activate(harness: &mut Harness, state: &mut State, control: &sf::Control, key: key::Named) {
                // Caller must already have focus: do not mask route/disclosure restoration.
                assert_eq!(harness.inspect(state).focused, [id(state, control)]);
                let expected = state.shared_folders_fixture.as_ref().unwrap().target(control).unwrap();
                let messages = harness.key(state, key);
                assert!(match messages.as_slice() {
                    [Message::SharedFoldersFixture(sf::Message::Activate(target))] => target == &expected,
                    [Message::SharedFolders(shared_folders_app::Message::Ui(message))] =>
                        matches!(message.as_ref(), sf::Message::Activate(target) if target == &expected),
                    _ => false,
                });
                for message in messages { harness.dispatch(state, message); }
            }
            fn project(harness: &mut Harness, state: &mut State, projection: sf::Projection) {
                harness.dispatch(state, Message::SharedFoldersFixtureObserved(projection));
            }
            fn assert_intent(state: &State, projection: &sf::Projection, expected: sf::Operation) {
                assert_eq!(state.shared_folders_fixture_intents.last(), Some(&sf::Intent {
                    scope: projection.scope.clone(), projection_revision: projection.revision, operation: expected,
                }));
                assert!(state.service_runtime.is_none() && state.swarm.is_none()
                    && state.pending_operation.is_none() && state.feature_context.is_none());
            }
            fn assert_full_text_horizontal(harness: &mut Harness, state: &State, expected: &str) {
                let probe = harness.inspect(state);
                let view = observe_view(harness, state);
                let (viewport, _, offset) = view.scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == expected).unwrap_or_else(||
                    panic!("missing full displayed value: {expected}")).1;
                assert!(bounds.width > 0.0 && bounds.x - offset.x >= viewport.x - 0.5
                    && bounds.x - offset.x + bounds.width <= viewport.x + viewport.width + 0.5,
                    "full value stays horizontally within actual body: {expected}, {bounds:?}, {viewport:?}");
            }
            fn assert_text_visible(harness: &mut Harness, state: &State, expected: &str) {
                let probe = harness.inspect(state);
                let view = observe_view(harness, state);
                let (viewport, _, offset) = view.scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == expected).unwrap().1;
                unified_visible(Rectangle { x: bounds.x - offset.x, y: bounds.y - offset.y, ..bounds },
                    viewport, expected);
            }

            fn review_details(harness: &mut Harness, state: &State, review: OpaqueId,
                share: &sf::ShareKey, expanded: bool) {
                let control = sf::Control::ReviewDetails(review, share.clone());
                let view = observe_view(harness, state);
                let record = view.controls.iter().find(|entry| entry.0 == id(state, &control)).unwrap();
                assert!(record.2, "local disclosure does not leave the owner pending");
                assert_eq!(record.4, Some(expanded));
                assert!(record.1.starts_with(if expanded { "Hide details for selected folder " }
                    else { "Show details for selected folder " }));
                for exact in [&share.account_id, &share.device_id, &share.public_key] {
                    assert!(!record.1.contains(exact), "action identity is separate from its concise accessible label");
                }
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(review)).is_some());
                let probe = harness.inspect(state);
                let (_, content, _) = view.scrolls[0];
                let mut preceding = probe.texts.iter().find(|(value, _)| value ==
                    "Only Start sharing makes this selected folder available. Opening it elsewhere does not start synchronization.").unwrap().1;
                for exact in [format!("Resource: {} / {}", share.resource.app_id, share.resource.resource_id),
                    format!("Account: {}", share.account_id), format!("Device: {}", share.device_id)] {
                    if expanded {
                        assert_full_text_horizontal(harness, state, &exact);
                        assert_text_visible(harness, state, &exact);
                        let bounds = probe.texts.iter().find(|(value, _)| value == &exact).unwrap().1;
                        assert!(preceding.y + preceding.height <= bounds.y + 0.5,
                            "full technical identity follows the complete access decision and legal note");
                        assert!(bounds.y >= content.y - 0.5 && bounds.y + bounds.height <= content.y + content.height + 0.5,
                            "the full original identity remains in the scroll content");
                        preceding = bounds;
                    } else {
                        assert!(!probe.texts.iter().any(|(value, _)| value == &exact),
                            "collapsed Review has no hidden full-identity descendant: {exact}");
                    }
                }
                let sf::Screen::Review(review) = &state.shared_folders_fixture.as_ref().unwrap().projection().screen
                    else { panic!("review helper requires original review"); };
                if expanded {
                    for value in [format!("Export: {} · Revision: {}", share.export_id, share.revision),
                        format!("App: {}", share.app_id), format!("Public key: {}", share.public_key)] {
                        assert_full_text_horizontal(harness, state, &value);
                    }
                    let sf::AccessSummary::Current(snapshot) = &review.recipients else { panic!("current review"); };
                    for account in &snapshot.accounts {
                        let full = probe.texts.iter().find(|(value, _)| value.contains(&format!(
                            "Account ID: {}", account.rights.account))).unwrap().0.clone();
                        assert_full_text_horizontal(harness, state, &full);
                    }
                    assert_full_text_horizontal(harness, state,
                        "Resource rights: Read and write · Requested: Read and write · Effective: Read-only");
                    assert_full_text_horizontal(harness, state,
                        "Resource rights: Read and write · Requested: Read and write · Effective: No access");
                    assert_full_text_horizontal(harness, state,
                        "Grant source — Group ID: fixture-family · Read and write");
                    assert_full_text_horizontal(harness, state,
                        "Resource group: Family · Group ID: fixture-family");
                } else {
                    assert_collapsed_access(harness, state, &review.recipients);
                }
            }
            fn tab_to_review_details(harness: &mut Harness, state: &State, control: &sf::Control) {
                for _ in 0..3 {
                    if harness.inspect(state).focused == [id(state, control)] { break; }
                    assert!(harness.key(state, key::Named::Tab).is_empty(), "Tab only traverses local controls");
                }
                assert_focus(harness, state, control, true);
            }
            fn tab_to_access(harness: &mut Harness, state: &State, control: &sf::Control, in_body: bool) {
                for _ in 0..8 {
                    if harness.inspect(state).focused == [id(state, control)] { break; }
                    assert!(harness.key(state, key::Named::Tab).is_empty(), "Tab traverses the actual Review controls");
                }
                assert_focus(harness, state, control, in_body);
            }
            fn draft(state: &State) -> FolderPolicy {
                let fixture = state.shared_folders_fixture.as_ref().unwrap();
                let sf::Screen::Review(review) = &fixture.projection().screen else { panic!("review draft"); };
                fixture.access_draft(review).expect("actual local draft").clone()
            }
            fn assert_access_checkbox(harness: &mut Harness, state: &State, control: &sf::Control, checked: bool) {
                let view = observe_view(harness, state);
                let record = view.controls.iter().find(|entry| entry.0 == id(state, control)).unwrap();
                assert_eq!(record.6, Some(checked));
                assert!(matches!(record.7, iced_winit::accessibility::ControlRole::CheckBox),
                    "access choice exposes checkbox semantics");
            }
            fn assert_access_footer(harness: &mut Harness, state: &State, controls: &[sf::Control]) {
                let view = observe_view(harness, state);
                let body = view.scrolls[0].0;
                for control in controls {
                    let record = view.controls.iter().find(|entry| entry.0 == id(state, control)).unwrap();
                    assert!(record.2, "the intended current footer action is enabled");
                    unified_visible(record.5, Rectangle::with_size(harness.size), "complete fixed access decision");
                    assert!(record.5.y >= body.y + body.height - 0.5);
                }
            }
            fn reject_review_target(state: &mut State, target: sf::SemanticTarget,
                projection: &sf::Projection, intents: &[sf::Intent]) {
                assert!(semantics::Target::SharedFoldersFixture(target.clone()).resolve(state).is_none());
                assert_eq!(update(state, Message::SharedFoldersFixture(sf::Message::Activate(target))).units(), 0);
                assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), projection);
                assert_eq!(state.shared_folders_fixture_intents.as_slice(), intents);
            }

            fn assert_copy_strip(harness: &mut Harness, state: &State, copy: &sf::Control,
                back: &sf::Control, status: &str) -> Rectangle {
                let probe = harness.inspect(state);
                let view = observe_view(harness, state);
                let (body, content, _) = view.scrolls[0];
                assert!(body.height > 0.0 && content.height > body.height + 100.0,
                    "the populated directory must really overflow its available main-root viewport");
                let cancel = view.controls.iter().find(|entry| entry.0 == id(state, copy)).unwrap().5;
                let back = view.controls.iter().find(|entry| entry.0 == id(state, back)).unwrap().5;
                let status = probe.texts.iter().find(|(value, _)| value == status).unwrap().1;
                for (bounds, label) in [(cancel, "fixed Cancel copy"), (status, "fixed copy feedback"),
                    (back, "fixed Back to shared folders")] {
                    unified_visible(bounds, Rectangle::with_size(harness.size), label);
                    assert!(bounds.y >= body.y + body.height - 0.5,
                        "copy status/actions stay outside the scrolling directory: {label}");
                }
                assert!(cancel.y + cancel.height <= back.y - 0.5
                    && status.y + status.height <= back.y - 0.5,
                    "copy strip and ordinary footer actions must not overlap");
                let sf::Screen::Browse(listing) = &state.shared_folders_fixture.as_ref().unwrap().projection().screen else {
                    panic!("copy strip requires the actual Browse projection");
                };
                for entry in &listing.entries {
                    entry.validate().expect("fixture entries obey the actual live-folder wire contract");
                }
                let copy = listing.copy.as_ref().unwrap();
                assert!(copy.file_name.len() <= 255, "copied filename remains a valid original entry name");
                let full_label = match &copy.phase {
                    sf::CopyPhase::Committed { destination, bytes, sha256 } =>
                        format!("{}. Saved to {destination}. {bytes} bytes. SHA-256: {sha256}.", copy.file_name),
                    _ => format!("Copy of {}", copy.file_name),
                };
                let strip = view.groups.iter().find(|(label, _)| label == &full_label).unwrap().1;
                unified_visible(strip, Rectangle::with_size(harness.size), "complete fixed copy strip");
                assert!(strip.y >= body.y + body.height - 0.5 && strip.y + strip.height <= back.y - 0.5);
                // Scroller operations report content coordinates. An offscreen
                // full directory entry can numerically overlap the fixed footer;
                // use the actual semantic group, not those coordinates, as owner.
                let owners: Vec<_> = view.group_identities.iter().filter(|(label, _)| label == &full_label).collect();
                assert_eq!(owners.len(), 1, "one exact full-identity copy group");
                let owner = owners[0].1;
                let controls: Vec<_> = view.group_controls.iter().filter(|(group, _)| *group == owner)
                    .map(|(_, id)| id.clone()).collect();
                assert_eq!(controls, [id(state, &sf::Control::CancelCopy(copy.id))],
                    "the fixed strip owns only the original copy's exact action");
                let captions: Vec<_> = view.group_texts.iter().filter(|(group, value, _)|
                    *group == owner && value.starts_with("Project notes-") && value.ends_with(".txt")).collect();
                assert_eq!(captions.len(), 1, "one filename caption inside the actual copy strip");
                let (_, caption, caption_bounds) = captions[0];
                assert!(caption.chars().count() <= 40 && caption.contains("...") && caption != &copy.file_name,
                    "the fixed summary is bounded while full identity remains in the scroll body: {caption:?}");
                unified_visible(*caption_bounds, strip, "complete bounded filename caption");
                let full_file = format!("File: {}", copy.file_name);
                let full = probe.texts.iter().find(|(value, _)| value == &full_file).unwrap().1;
                assert!(full.y >= content.y - 0.5 && full.y + full.height <= content.y + content.height + 0.5,
                    "the exact unabridged filename is in the scroll content");
                assert_full_text_horizontal(harness, state, &full_file);
                if let sf::CopyPhase::Committed { destination, .. } = &copy.phase {
                    let full_destination = format!("Saved to: {destination}");
                    let raw = probe.texts.iter().find(|(value, _)| value == &full_destination).unwrap().1;
                    assert!(raw.y >= content.y - 0.5 && raw.y + raw.height <= content.y + content.height + 0.5,
                        "the exact committed destination is in the scroll content");
                    assert_full_text_horizontal(harness, state, &full_destination);
                }
                strip
            }

            let own_key = key("photos", "b");
            let available_key = key("references", "c");
            let mut projection = sf::Projection {
                scope: sf::Scope { controller: OpaqueId::new(), account_id: "a".repeat(64), generation: 41 },
                revision: 1, catalog: sf::CatalogState::Ready,
                own: vec![sf::OwnShare { additions: None, upload_cleanup: None,
                    key: own_key.clone(), name: "Project photos".into(),
                    local_path: "/owned/shared-folder-fixture/selected-project-photos".into(),
                    recipients: access(false, false), phase: sf::ExportPhase::Sharing,
                    cleanup_pending: false, io_joined: false, provider_outputs_settled: true, notification_pending: false, announcement_incomplete: false,
                    stop_available: true, manage_access_available: false,
                }],
                available: vec![sf::AvailableShare {
                    key: available_key.clone(), name: "Reference documents".into(), device_name: "Studio laptop".into(),
                    issue: None, browse_available: true,
                }],
                addition_recovery: Vec::new(), pending_notifications: 0,
                choose_available: true, refresh_available: true, screen: sf::Screen::Overview,
            };
            let mut state = empty_state();
            state.screen = Screen::Dashboard;
            state.tab = Tab::Files;
            state.public_key = projection.scope.account_id.clone();
            state.snapshot.local_public_key = state.public_key.clone();
            state.snapshot_loaded = true;
            state.feature_generation = projection.scope.generation;
            state.theme_mode = ThemeMode::Light;
            state.reduced_motion = true;
            state.page_transition = 1.0;
            state.shared_folders_fixture = Some(sf::State::new(projection.clone()));
            let mut harness = Harness::with_bundled_font(Size::new(1280.0, 720.0));
            if scenario == SharedFoldersScenario::Overview {
                let peer_key = key("archive", "d");
                let mut peer = projection.own[0].clone();
                peer.key = peer_key.clone();
                peer.local_path = "/owned/shared-folder-fixture/archived-project-photos".into();
                projection.own.push(peer);
                projection.pending_notifications = 2;
                state.shared_folders_fixture = Some(sf::State::new(projection.clone()));
                state.files_pane = FilesPane::SharedFolders;
                harness.render_view = super::view;
                let details = sf::Control::Details(peer_key.clone());
                let other_details = sf::Control::Details(own_key.clone());
                let header = |view: &ViewProbe, state: &State| {
                    [sf::Control::Choose, sf::Control::Refresh].map(|control| {
                        let action = view.controls.iter().find(|row| row.0 == id(state, &control)).unwrap();
                        assert!(action.2, "the current fixed header action is enabled");
                        action.5
                    })
                };
                let group_bounds = |view: &ViewProbe, prefix: &str| {
                    let mut groups = view.groups.iter().filter(|(label, _)| label.starts_with(prefix));
                    let bounds = groups.next().unwrap_or_else(|| panic!("missing mounted group {prefix}")).1;
                    assert!(groups.next().is_none(), "ambiguous mounted group {prefix}");
                    bounds
                };

                // Both windows are wider than 640: only the actual pane crosses
                // the threshold, thanks to the Files workspace sidebar and inset.
                for (step, (width, gap)) in [(880.0, 6.0), (940.0, 8.0), (880.0, 6.0)].into_iter().enumerate() {
                    harness.size = Size::new(width, 560.0);
                    harness.dispatch(&mut state, Message::Resized(width));
                    if step == 0 {
                        focus(&mut harness, &state, &details);
                    }
                    assert_focus(&mut harness, &state, &details, true);
                    let probe = harness.inspect(&state);
                    let view = observe_view(&mut harness, &state);
                    let pane = group_bounds(&view, "Shared folders");
                    assert!(pane.width < width && (pane.width < 640.0) == (gap == 6.0), "{pane:?}");
                    let a = group_bounds(&view, "Project photos (folder photos;");
                    let b = group_bounds(&view, "Project photos (folder archive;");
                    let received = group_bounds(&view, "Reference documents. Read-only browsing.");
                    let text_in = |card: Rectangle, value: &str| {
                        let mut matches = probe.texts.iter().filter(|(text, bounds)| {
                            text == value && bounds.y >= card.y && bounds.y + bounds.height <= card.y + card.height + 0.5
                        });
                        let bounds = matches.next().unwrap_or_else(|| panic!("missing {value} in {card:?}")).1;
                        assert!(matches.next().is_none(), "duplicate {value} in {card:?}");
                        bounds
                    };
                    for (card, title, subtitle) in [
                        (a, "Project photos", "Read-only · This device"),
                        (b, "Project photos", "Read-only · This device"),
                        (received, "Reference documents", "Read-only browsing · From Studio laptop"),
                    ] {
                        let title = text_in(card, title);
                        let subtitle = text_in(card, subtitle);
                        let measured = subtitle.y - (title.y + title.height);
                        assert!((measured - gap).abs() <= 0.5, "pane {pane:?}, measured gap {measured}, expected {gap}");
                    }
                    let y = |label: &str| probe.texts.iter().find(|(text, _)| text == label).unwrap().1.y;
                    assert!(y("Shared from this device") < a.y && a.y < b.y);
                    assert!(b.y + b.height <= y("Available to you") + 0.5 && y("Available to you") < received.y);
                    let [choose, refresh] = header(&view, &state);
                    assert!(choose.x + choose.width <= refresh.x + 0.5);
                    for action in [choose, refresh] {
                        unified_visible(action, pane, "fixed Overview action");
                        assert!(action.y + action.height <= view.scrolls[0].0.y + 0.5);
                    }
                }

                // Page the named body from the fixed header. No other scroll
                // translation or header rectangle should move with that body.
                focus(&mut harness, &state, &sf::Control::Choose);
                let body_id = state.shared_folders_fixture.as_ref().unwrap().body_id();
                let scroll_offsets = |probe: Probe| {
                    let mut body = None;
                    let mut others = Vec::new();
                    for (id, _viewport, _content, translation) in probe.scrolls {
                        if id == body_id {
                            assert!(body.replace(translation.y).is_none(), "duplicate named Overview body");
                        } else {
                            others.push((id, translation));
                        }
                    }
                    (body.expect("mounted named Overview body"), others)
                };
                let (body_before, other_before) = scroll_offsets(harness.inspect(&state));
                let before = observe_view(&mut harness, &state);
                let event = keyboard::tests::page_key(true, keys::Modifiers::empty());
                let (messages, statuses) = harness.event(&state, std::slice::from_ref(&event));
                assert!(messages.is_empty() && statuses.len() == 1);
                let page = key_event(event, statuses[0], iced::window::Id::unique()).unwrap();
                assert!(matches!(&page, Message::PageConfirmation(true)));
                harness.dispatch(&mut state, page);
                let after = observe_view(&mut harness, &state);
                let (body_after, other_after) = scroll_offsets(harness.inspect(&state));
                assert!(body_after > body_before + 0.5);
                assert_eq!(other_before, other_after);
                assert_eq!(header(&before, &state), header(&after, &state));
                assert_focus(&mut harness, &state, &sf::Control::Choose, false);

                focus(&mut harness, &state, &details);
                activate(&mut harness, &mut state, &details, key::Named::Enter);
                let fixture = state.shared_folders_fixture.as_ref().unwrap();
                assert!(fixture.expanded(&peer_key) && !fixture.expanded(&own_key));
                assert_full_text_horizontal(&mut harness, &state, &format!("Local folder: {}", projection.own[1].local_path));
                assert_focus(&mut harness, &state, &details, true);
                activate(&mut harness, &mut state, &details, key::Named::Space);

                // Capture the actual queued Main action while the second same-name
                // card still owns focus. Independently revoke the bridge scope
                // and then the presentation revision without changing its key.
                let queued = match harness.key(&state, key::Named::Enter).as_slice() {
                    [Message::SharedFolders(shared_folders_app::Message::Ui(message))] => {
                        let sf::Message::Activate(target) = message.as_ref();
                        target.clone()
                    }
                    other => panic!("expected one mounted Shared folders action: {other:?}"),
                };
                assert_eq!(Some(queued.clone()), state.shared_folders_fixture.as_ref().unwrap().target(&details));
                assert!(semantics::Target::SharedFolders(queued.clone()).resolve(&state).is_some());
                state.feature_generation += 1;
                reject_files_target(&mut state, queued.clone(), &projection, &[]);
                state.feature_generation = projection.scope.generation;
                assert!(semantics::Target::SharedFolders(queued.clone()).resolve(&state).is_some());
                projection.revision += 1;
                project(&mut harness, &mut state, projection.clone());
                reject_files_target(&mut state, queued, &projection, &[]);
                assert!(!state.shared_folders_fixture.as_ref().unwrap().expanded(&peer_key));

                let stop = sf::Control::Stop(peer_key.clone());
                let keep = sf::Control::CancelStop(peer_key.clone());
                focus(&mut harness, &state, &stop);
                activate(&mut harness, &mut state, &stop, key::Named::Enter);
                assert_focus(&mut harness, &state, &keep, false);
                assert_text_visible(&mut harness, &state, &format!("Local folder: {}", projection.own[1].local_path));
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&other_details).is_none());
                // The stock harness applies the deferred focus Task after the
                // actual reducer cancels Stop and remounts the Overview.
                activate(&mut harness, &mut state, &keep, key::Named::Space);
                assert_focus(&mut harness, &state, &stop, true);
                assert_ne!(id(&state, &stop), id(&state, &sf::Control::Stop(own_key)));
                assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &projection);

                let notice = "2 saved folder stop notices await delivery. Other devices may still show an old sharing status.";
                let empty = ["No folders are shared from this device.",
                    "No shared folders are currently available to this account."];
                let reconnect = "Use Refresh to reconnect.";
                for (catalog, status, cached) in [
                    (sf::CatalogState::Loading, Some("Loading shared folders..."), true),
                    (sf::CatalogState::Failed(sf::Issue::RegistrationChanged), Some("Shared folders needs to reconnect."), true),
                    (sf::CatalogState::Loading, Some("Loading shared folders..."), false),
                    (sf::CatalogState::Failed(sf::Issue::RegistrationChanged), Some("Shared folders needs to reconnect."), false),
                    (sf::CatalogState::Ready, None, false),
                ] {
                    projection.catalog = catalog.clone();
                    projection.revision += 1;
                    if !cached {
                        projection.own.clear();
                        projection.available.clear();
                    }
                    project(&mut harness, &mut state, projection.clone());
                    let probe = harness.inspect(&state);
                    let view = observe_view(&mut harness, &state);
                    let count = |value: &str| probe.texts.iter().filter(|(text, _)| text == value).count();
                    assert_eq!(count("Project photos"), if cached { 2 } else { 0 });
                    assert_eq!(count("Reference documents"), cached as usize);
                    assert_eq!(count(notice), 1);
                    assert!(!view.semantic_texts.iter().any(|(label, role, live)| {
                        label == notice && (*role == TextRole::Status || *live)
                    }));
                    let statuses: Vec<_> = view.semantic_texts.iter().filter(|(label, _, _)| {
                        label == "Loading shared folders..." || label == "Shared folders needs to reconnect."
                    }).map(|(label, role, live)| (label.as_str(), *role, *live)).collect();
                    if let Some(status) = status {
                        assert_eq!(count(status), 1);
                        assert!(statuses.as_slice() == [(status, TextRole::Status, true)]);
                    } else {
                        assert!(statuses.is_empty());
                    }
                    assert_eq!(count(reconnect), matches!(catalog, sf::CatalogState::Failed(_)) as usize);
                    for label in empty {
                        assert_eq!(count(label), matches!(catalog, sf::CatalogState::Ready) as usize);
                    }
                }
                assert!(state.shared_folders_fixture_intents.is_empty());
                assert!(state.service_runtime.is_none() && state.swarm.is_none()
                    && state.pending_operation.is_none() && state.feature_context.is_none());
                return;
            }
            if scenario == SharedFoldersScenario::Inspection {
                projection.available.clear();
                projection.choose_available = false;
                projection.own[0].phase = sf::ExportPhase::Failed(sf::Issue::Unavailable);
                projection.own[0].stop_available = false;
                projection.own[0].cleanup_pending = true;
                projection.own[0].upload_cleanup = Some(sf::UploadCleanup {
                    storage_entered: true, staging_retired: false,
                    recovery_locator: Some(format!(".centeral-folder-upload-{}", "1".repeat(32))),
                    retained_receipts: 1, cleanup_pending: true, retained_recovery: true,
                });
                let saved_row = projection.own[0].clone();
                state.shared_folders_fixture = Some(sf::State::new(projection.clone()));
                state.theme_mode = ThemeMode::Dark;
                state.files_pane = FilesPane::SharedFolders;
                harness.size = Size::new(520.0, 480.0);
                harness.render_view = super::view;
                harness.dispatch(&mut state, Message::Resized(520.0));
                harness.settle(&mut state);
                let inspect = sf::Control::InspectRecovery(own_key.clone());
                focus(&mut harness, &state, &inspect);
                assert_focus(&mut harness, &state, &inspect, true);
                activate(&mut harness, &mut state, &inspect, key::Named::Enter);
                assert_intent(&state, &projection, sf::Operation::InspectRecovery(own_key.clone()));
                let review_id = OpaqueId::new();
                projection.revision += 1;
                projection.screen = sf::Screen::Review(sf::Review {
                    id: review_id, key: own_key.clone(), name: "Saved recovery".into(),
                    local_path: "/owned/selected-folder".into(), recipients: sf::AccessSummary::Unavailable(sf::Issue::Unavailable),
                    purpose: sf::ReviewPurpose::InspectRecovery { report: Some(sf::RecoveryInspection {
                        saved_operations: 2, unresolved_operations: 1,
                        empty_cleanup: None,
                    }) }, access: None, additions: None, phase: sf::ExportPhase::Ready,
                    start_available: false, cancel_available: true,
                });
                project(&mut harness, &mut state, projection.clone());
                let close = sf::Control::CancelReview(review_id);
                assert!(!observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.1.contains("Start sharing") || control.1.contains("Finish cleanup")));
                let count = "2 saved operations · 1 unresolved";
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == count).unwrap().1;
                let limit = "These records do not verify current file contents or restore the original sharing session. Saved recovery remains.";
                let limit_bounds = probe.texts.iter().find(|(text, _)| text == limit).unwrap().1;
                let bottom = (bounds.y + bounds.height).max(limit_bounds.y + limit_bounds.height);
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bottom - viewport.y - viewport.height).max(0.0)) },
                    ),
                ));
                files_render_capture(&mut harness, &state, 1, "shared-folders-inspection-report-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, count);
                assert_text_visible(&mut harness, &state, limit);
                assert_full_text_horizontal(&mut harness, &state, limit);
                focus(&mut harness, &state, &close);
                assert_focus(&mut harness, &state, &close, false);
                activate(&mut harness, &mut state, &close, key::Named::Space);
                assert_intent(&state, &projection, sf::Operation::CancelReview { review: review_id, share: own_key.clone() });
                projection.revision += 1;
                if let sf::Screen::Review(review) = &mut projection.screen {
                    review.phase = sf::ExportPhase::Stopping;
                    review.cancel_available = false;
                }
                project(&mut harness, &mut state, projection.clone());
                let waiting = "Waiting for inspection to close.";
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == waiting).unwrap().1;
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y + bounds.height - viewport.y - viewport.height).max(0.0)) },
                    ),
                ));
                files_render_capture(&mut harness, &state, 1, "shared-folders-inspection-closing-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, waiting);
                assert!(observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.0 == id(&state, &close) && !control.2));
                assert!(harness.inspect(&state).texts.iter().any(|(text, _)| text == count),
                    "a retained report does not hide the actual pending join");
                projection.revision += 1;
                projection.screen = sf::Screen::Overview;
                project(&mut harness, &mut state, projection.clone());
                assert_eq!(projection.own[0], saved_row, "inspection never retires saved recovery");
                assert_focus(&mut harness, &state, &inspect, true);
                // A changed current binding invalidates the report; it cannot leave
                // successful counts beside an unavailable operation.
                projection.revision += 1;
                projection.screen = sf::Screen::Review(sf::Review {
                    id: review_id, key: own_key.clone(), name: "Saved recovery".into(), local_path: String::new(),
                    recipients: sf::AccessSummary::Unavailable(sf::Issue::Changed),
                    purpose: sf::ReviewPurpose::InspectRecovery { report: None }, access: None, additions: None,
                    phase: sf::ExportPhase::Failed(sf::Issue::Changed), start_available: false, cancel_available: true,
                });
                project(&mut harness, &mut state, projection.clone());
                let error = harness.inspect(&state).texts.into_iter().find(|(text, _)| text.starts_with("Recovery could not be completed:")).unwrap().0;
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == &error).unwrap().1;
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y + bounds.height - viewport.y - viewport.height).max(0.0)) },
                    ),
                ));
                files_render_capture(&mut harness, &state, 1, "shared-folders-inspection-changed-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, &error);
                assert!(!harness.inspect(&state).texts.iter().any(|(text, _)| text == count));
                assert_focus(&mut harness, &state, &close, false);
                let event = iced::Event::Keyboard(keys::Event::KeyPressed {
                    key: keys::Key::Named(key::Named::Escape), modified_key: keys::Key::Named(key::Named::Escape),
                    physical_key: key::Physical::Code(key::Code::Escape), location: keys::Location::Standard,
                    modifiers: keys::Modifiers::empty(), text: None, repeat: false,
                });
                let (messages, statuses) = harness.event(&state, std::slice::from_ref(&event));
                assert!(messages.is_empty());
                harness.dispatch(&mut state, key_event(event, statuses[0], iced::window::Id::unique())
                    .expect("ordinary inspection Escape routing"));
                assert_intent(&state, &projection, sf::Operation::CancelReview { review: review_id, share: own_key.clone() });
                // These projections exercise only the explicit new-format UI
                // decision. They do not fabricate a storage or completion proof.
                projection.revision += 1;
                projection.screen = sf::Screen::Overview;
                project(&mut harness, &mut state, projection.clone());
                assert_focus(&mut harness, &state, &inspect, true);
                let eligible_id = OpaqueId::new();
                projection.revision += 1;
                projection.screen = sf::Screen::Review(sf::Review {
                    id: eligible_id, key: own_key.clone(), name: "Saved recovery".into(),
                    local_path: "/owned/selected-folder".into(),
                    recipients: sf::AccessSummary::Unavailable(sf::Issue::Unavailable),
                    purpose: sf::ReviewPurpose::InspectRecovery { report: Some(sf::RecoveryInspection {
                        saved_operations: 0, unresolved_operations: 0,
                        empty_cleanup: Some(sf::EmptyRecoveryState::Eligible),
                    }) }, access: None, additions: None, phase: sf::ExportPhase::Ready,
                    start_available: false, cancel_available: true,
                });
                project(&mut harness, &mut state, projection.clone());
                let remove = sf::Control::RetireEmptyRecovery(eligible_id);
                let eligible_close = sf::Control::CancelReview(eligible_id);
                let explanation = "This private recovery directory is empty. Remove only its saved metadata? Your files and shared folders will not be removed. Pending device notifications remain separate.";
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == explanation).unwrap().1;
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y + bounds.height - viewport.y - viewport.height).max(0.0)) },
                    ),
                ));
                focus(&mut harness, &state, &remove);
                files_render_capture(&mut harness, &state, 1, "shared-folders-empty-recovery-confirm-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, explanation);
                assert_full_text_horizontal(&mut harness, &state, explanation);
                assert_focus(&mut harness, &state, &remove, false);
                assert!(!observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.1.contains("Start sharing") || control.1.contains("Finish cleanup")));
                // Close is still an ordinary non-mutating choice before consent.
                focus(&mut harness, &state, &eligible_close);
                activate(&mut harness, &mut state, &eligible_close, key::Named::Space);
                assert_intent(&state, &projection, sf::Operation::CancelReview {
                    review: eligible_id, share: own_key.clone() });
                projection.revision += 1;
                projection.screen = sf::Screen::Overview;
                project(&mut harness, &mut state, projection.clone());
                assert_eq!(projection.own[0], saved_row, "Cancel preserves the saved recovery row");
                assert_focus(&mut harness, &state, &inspect, true);
                let removal_id = OpaqueId::new();
                projection.revision += 1;
                projection.screen = sf::Screen::Review(sf::Review {
                    id: removal_id, key: own_key.clone(), name: "Saved recovery".into(),
                    local_path: "/owned/selected-folder".into(),
                    recipients: sf::AccessSummary::Unavailable(sf::Issue::Unavailable),
                    purpose: sf::ReviewPurpose::InspectRecovery { report: Some(sf::RecoveryInspection {
                        saved_operations: 0, unresolved_operations: 0,
                        empty_cleanup: Some(sf::EmptyRecoveryState::Eligible),
                    }) }, access: None, additions: None, phase: sf::ExportPhase::Ready,
                    start_available: false, cancel_available: true,
                });
                project(&mut harness, &mut state, projection.clone());
                let remove = sf::Control::RetireEmptyRecovery(removal_id);
                let close = sf::Control::CancelReview(removal_id);
                focus(&mut harness, &state, &remove);
                activate(&mut harness, &mut state, &remove, key::Named::Enter);
                assert_intent(&state, &projection, sf::Operation::RetireEmptyRecovery {
                    review: removal_id, share: own_key.clone() });
                projection.revision += 1;
                if let sf::Screen::Review(review) = &mut projection.screen {
                    review.phase = sf::ExportPhase::Opening;
                    if let sf::ReviewPurpose::InspectRecovery { report: Some(report) } = &mut review.purpose {
                        report.empty_cleanup = Some(sf::EmptyRecoveryState::Retiring);
                    }
                }
                project(&mut harness, &mut state, projection.clone());
                focus(&mut harness, &state, &close);
                files_render_capture(&mut harness, &state, 1, "shared-folders-empty-recovery-retiring-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, "Removing the confirmed empty recovery data and saving the local result…");
                assert_focus(&mut harness, &state, &close, false);
                assert!(!observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.1 == "Remove empty recovery data"));
                // Separate cleanup-qualification failure: the ordinary read
                // report remains valid, but it grants no cleanup action.
                projection.revision += 1;
                if let sf::Screen::Review(review) = &mut projection.screen {
                    review.phase = sf::ExportPhase::Failed(sf::Issue::Unavailable);
                    review.purpose = sf::ReviewPurpose::InspectRecovery { report: Some(sf::RecoveryInspection {
                        saved_operations: 0, unresolved_operations: 0, empty_cleanup: None,
                    }) };
                }
                project(&mut harness, &mut state, projection.clone());
                let error = harness.inspect(&state).texts.into_iter().find(|(text, _)|
                    text.starts_with("Recovery could not be completed:")).unwrap().0;
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let bounds = probe.texts.iter().find(|(text, _)| text == &error).unwrap().1;
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some((bounds.y + bounds.height - viewport.y - viewport.height).max(0.0)) },
                    ),
                ));
                files_render_capture(&mut harness, &state, 1, "shared-folders-empty-recovery-error-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, &error);
                assert_focus(&mut harness, &state, &close, false);
                assert!(harness.inspect(&state).texts.iter().any(|(text, _)| text == "0 saved operations · 0 unresolved"));
                assert!(!observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.1 == "Remove empty recovery data"));
                assert_eq!(projection.own[0], saved_row, "A failed qualification is not retirement proof");
                // Separate completed-result projection: only the actor's typed
                // receipt path may produce this state in the real application.
                projection.revision += 1;
                projection.own.clear();
                if let sf::Screen::Review(review) = &mut projection.screen {
                    review.phase = sf::ExportPhase::Ready;
                    review.purpose = sf::ReviewPurpose::InspectRecovery { report: Some(sf::RecoveryInspection {
                        saved_operations: 0, unresolved_operations: 0,
                        empty_cleanup: Some(sf::EmptyRecoveryState::Completed),
                    }) };
                }
                project(&mut harness, &mut state, projection.clone());
                files_render_capture(&mut harness, &state, 1, "shared-folders-empty-recovery-completed-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, "Empty recovery data removed. The local result is saved. This does not confirm delivery to other devices or restart sharing.");
                assert_focus(&mut harness, &state, &close, false);
                assert!(!observe_view(&mut harness, &state).controls.iter().any(|control|
                    control.1 == "Remove empty recovery data"));
                activate(&mut harness, &mut state, &close, key::Named::Space);
                assert_intent(&state, &projection, sf::Operation::CancelReview {
                    review: removal_id, share: own_key.clone() });
                projection.revision += 1;
                projection.screen = sf::Screen::Overview;
                project(&mut harness, &mut state, projection.clone());
                files_render_capture(&mut harness, &state, 1, "shared-folders-empty-recovery-returned-overview-dark-520x480.rgba");
                assert_focus(&mut harness, &state, &sf::Control::Refresh, false);
                return;
            }
            if scenario == SharedFoldersScenario::Announcement {
                let notice = "Sharing is active on this device. Some devices may not see the folder.";
                projection.own[0].announcement_incomplete = true;
                projection.own[0].manage_access_available = true;
                projection.available.clear();
                projection.choose_available = false;
                state.shared_folders_fixture = Some(sf::State::new(projection.clone()));
                state.theme_mode = ThemeMode::Dark;
                state.files_pane = FilesPane::SharedFolders;
                harness.size = Size::new(520.0, 480.0);
                harness.render_view = super::view;
                harness.dispatch(&mut state, Message::Resized(520.0));
                harness.settle(&mut state);
                let stop = sf::Control::Stop(own_key.clone());
                let manage = sf::Control::ManageAccess(own_key.clone());
                // Inspect the status context before focus reveals the lower Stop control.
                // Use actual layout bounds rather than assuming the notice fits at offset zero.
                let probe = harness.inspect(&state);
                let (viewport, _, _) = observe_view(&mut harness, &state).scrolls[0];
                let status = probe.texts.iter().find(|(text, _)| text == "Sharing").unwrap().1;
                let feedback = probe.texts.iter().find(|(text, _)| text == notice).unwrap().1;
                let bottom = (status.y + status.height).max(feedback.y + feedback.height);
                let offset = (bottom - viewport.y - viewport.height).max(0.0);
                harness.apply(&state, iced::advanced::widget::operate(
                    iced::advanced::widget::operation::scrollable::scroll_to(
                        state.shared_folders_fixture.as_ref().unwrap().body_id(),
                        scrollable::AbsoluteOffset { x: Some(0.0), y: Some(offset) },
                    ),
                ));
                // Retain this exact visual state even if a full-visibility assertion fails.
                files_render_capture(&mut harness, &state, 1,
                    "shared-folders-announcement-incomplete-dark-520x480.rgba");
                assert_text_visible(&mut harness, &state, "Sharing");
                assert_text_visible(&mut harness, &state, notice);
                assert_full_text_horizontal(&mut harness, &state, notice);
                let observed = observe_view(&mut harness, &state);
                assert!(observed.controls.iter().any(|entry| entry.0 == id(&state, &manage) && entry.2));
                assert!(observed.controls.iter().any(|entry| entry.0 == id(&state, &stop) && entry.2));
                assert!(!harness.inspect(&state).texts.iter().any(|(text, _)|
                    text == "Cleanup pending" || text == "Stopped locally · Notification pending"));
                focus(&mut harness, &state, &stop);
                assert_focus(&mut harness, &state, &stop, true);
                activate(&mut harness, &mut state, &stop, key::Named::Enter);
                let confirm = sf::Control::ConfirmStop(own_key.clone());
                focus(&mut harness, &state, &confirm);
                activate(&mut harness, &mut state, &confirm, key::Named::Space);
                assert_intent(&state, &projection, sf::Operation::Stop(own_key.clone()));
                projection.revision += 1;
                projection.own[0].phase = sf::ExportPhase::Stopped;
                projection.own[0].io_joined = true;
                projection.own[0].stop_available = false;
                projection.own[0].manage_access_available = false;
                project(&mut harness, &mut state, projection);
                assert!(!harness.inspect(&state).texts.iter().any(|(text, _)| text == notice),
                    "a historical announcement cannot label a stopped owner active");
                return;
            }
            harness.render_view = render_unbound;
            harness.settle(&mut state);
            let unbound = observe_view(&mut harness, &state);
            assert!(!unbound.controls.is_empty() && unbound.controls.iter().all(|entry| !entry.2));
            assert!(harness.inspect(&state).focused.is_empty());
            let unbound_enter = iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(key::Named::Enter),
                modified_key: keys::Key::Named(key::Named::Enter),
                physical_key: key::Physical::Code(key::Code::Enter),
                location: keys::Location::Standard, modifiers: keys::Modifiers::empty(),
                text: None, repeat: false,
            });
            assert!(harness.event(&state, &[unbound_enter]).0.is_empty());
            assert!(state.shared_folders_fixture_intents.is_empty());
            harness.render_view = render;
            harness.settle(&mut state);
            focus(&mut harness, &state, &sf::Control::Choose);
            assert_focus(&mut harness, &state, &sf::Control::Choose, false);
            for text in ["Shared from this device", "Project photos", "Available to you", "Reference documents"] {
                assert_text_visible(&mut harness, &state, text);
            }
            assert_text_visible(&mut harness, &state, "Access");
            assert_text_visible(&mut harness, &state, "You · Read-only");
            assert_collapsed_access(&mut harness, &state, &projection.own[0].recipients);
            files_render_capture(&mut harness, &state, 1, "shared-folders-private-overview-light-1280x720.rgba");

            // Actual keyboard disclosure plus stable same-control collapse, not a reducer-only assertion.
            let details = sf::Control::Details(own_key.clone());
            focus(&mut harness, &state, &details);
            activate(&mut harness, &mut state, &details, key::Named::Enter);
            assert!(state.shared_folders_fixture.as_ref().unwrap().expanded(&own_key));
            assert_focus(&mut harness, &state, &details, true);
            let metadata = observe_view(&mut harness, &state);
            let described = metadata.controls.iter().find(|entry| entry.0 == id(&state, &details)).unwrap();
            assert_eq!(described.4, Some(true));
            assert_eq!(described.1, "Hide details for Project photos");
            assert!(!described.1.contains(&own_key.account_id) && !described.1.contains(&own_key.device_id));
            for value in [format!("Account: {}", own_key.account_id), format!("Device: {}", own_key.device_id),
                format!("Public key: {}", own_key.public_key), format!("Local folder: {}", projection.own[0].local_path)] {
                assert_full_text_horizontal(&mut harness, &state, &value);
            }
            activate(&mut harness, &mut state, &details, key::Named::Space);
            assert_focus(&mut harness, &state, &details, true);
            assert!(!state.shared_folders_fixture.as_ref().unwrap().expanded(&own_key));
            assert!(state.shared_folders_fixture_intents.is_empty());

            // Real compact Files header/tabs plus the original Stop decision, with local identity disclosure.
            harness.size = Size::new(520.0, 480.0);
            state.files_pane = FilesPane::SharedFolders;
            harness.render_view = super::view;
            harness.dispatch(&mut state, Message::Resized(520.0));
            harness.settle(&mut state);
            let stop = sf::Control::Stop(own_key.clone());
            focus(&mut harness, &state, &stop);
            activate(&mut harness, &mut state, &stop, key::Named::Enter);
            let keep = sf::Control::CancelStop(own_key.clone());
            let confirm_stop = sf::Control::ConfirmStop(own_key.clone());
            let stop_details_id = id(&state, &details);
            assert_focus(&mut harness, &state, &keep, false);
            assert_access_footer(&mut harness, &state, &[keep.clone(), confirm_stop.clone()]);
            for value in ["Stop sharing Project photos?".to_owned(),
                "New reads will stop. Copies already saved elsewhere cannot be recalled. Cleanup may take time.".into(),
                format!("Local folder: {}", projection.own[0].local_path)] {
                assert_text_visible(&mut harness, &state, &value);
            }
            let exact_stop_details = [format!("Account: {}", own_key.account_id),
                format!("Device: {}", own_key.device_id),
                format!("Export: {} · Revision: {}", own_key.export_id, own_key.revision),
                format!("Resource: {} / {}", own_key.resource.app_id, own_key.resource.resource_id),
                format!("Public key: {}", own_key.public_key), format!("App: {}", own_key.app_id)];
            let view = observe_view(&mut harness, &state);
            let confirm = view.controls.iter().find(|entry| entry.0 == id(&state, &confirm_stop)).unwrap();
            assert!(confirm.2 && confirm.1 == format!("Stop sharing Project photos. Local folder: {}", projection.own[0].local_path));
            assert!(view.controls.iter().any(|entry| entry.0 == stop_details_id && entry.2 && entry.4 == Some(false)));
            let collapsed = harness.inspect(&state);
            for value in &exact_stop_details {
                assert!(!collapsed.texts.iter().any(|(text, _)| text == value), "collapsed Stop has no hidden raw identity text");
            }
            assert!(view.controls.iter().all(|entry| !entry.1.contains(&own_key.account_id)
                && !entry.1.contains(&own_key.device_id) && !entry.1.contains(&own_key.public_key)));
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Details(available_key.clone())).is_none());
            files_render_capture(&mut harness, &state, 1, "shared-folders-stop-confirmation-light-520x480.rgba");

            let queued_confirm = state.shared_folders_fixture.as_ref().unwrap().target(&confirm_stop).unwrap();
            tab_to_review_details(&mut harness, &state, &details);
            activate(&mut harness, &mut state, &details, key::Named::Enter);
            assert_eq!(id(&state, &details), stop_details_id);
            assert!(state.shared_folders_fixture.as_ref().unwrap().expanded(&own_key));
            assert_focus(&mut harness, &state, &details, true);
            assert_access_footer(&mut harness, &state, &[keep.clone(), confirm_stop.clone()]);
            let expanded = observe_view(&mut harness, &state);
            assert!(expanded.controls.iter().any(|entry| entry.0 == stop_details_id && entry.4 == Some(true)));
            let (_, content, _) = expanded.scrolls[0];
            for value in &exact_stop_details {
                assert_full_text_horizontal(&mut harness, &state, value);
                let bounds = harness.inspect(&state).texts.iter().find(|(text, _)| text == value).unwrap().1;
                assert!(bounds.y >= content.y - 0.5 && bounds.y + bounds.height <= content.y + content.height + 0.5,
                    "complete original Stop identity stays in the scroll content");
            }
            assert_text_visible(&mut harness, &state, &format!("Public key: {}", own_key.public_key));
            assert_text_visible(&mut harness, &state, &format!("App: {}", own_key.app_id));
            reject_review_target(&mut state, queued_confirm, &projection, &[]);

            // Ordinary PageUp through the actual root subscription moves back toward the named consequence.
            let before_page = observe_view(&mut harness, &state).scrolls[0].2.y;
            assert!(before_page > 0.5, "expanded complete identity genuinely needs the compact body scroll");
            let event = keyboard::tests::page_key(false, keys::Modifiers::empty());
            let (messages, statuses) = harness.event(&state, std::slice::from_ref(&event));
            assert!(messages.is_empty());
            assert_eq!(statuses.len(), 1);
            let routed = key_event(event, statuses[0], iced::window::Id::unique()).unwrap();
            assert!(matches!(&routed, Message::PageConfirmation(false)));
            harness.dispatch(&mut state, routed);
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y < before_page - 0.5);
            assert_eq!(harness.inspect(&state).focused.as_slice(), std::slice::from_ref(&stop_details_id));
            activate(&mut harness, &mut state, &details, key::Named::Space);
            assert_focus(&mut harness, &state, &details, true);
            assert!(!state.shared_folders_fixture.as_ref().unwrap().expanded(&own_key));
            assert!(exact_stop_details.iter().all(|value| !harness.inspect(&state).texts.iter().any(|(text, _)| text == value)));
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &projection);
            assert!(state.shared_folders_fixture_intents.is_empty());
            tab_to_additions(&mut harness, &state, &keep, false);
            activate(&mut harness, &mut state, &keep, key::Named::Space);
            assert_focus(&mut harness, &state, &stop, true);
            assert!(state.shared_folders_fixture_intents.is_empty());
            harness.render_view = render;
            harness.settle(&mut state);

            // New observations revoke both queued semantic and ordinary actions; older/foreign observations do not replace state.
            let browse = sf::Control::Browse(available_key.clone());
            let stale = state.shared_folders_fixture.as_ref().unwrap().target(&browse).unwrap();
            let older = projection.clone();
            projection.revision += 1;
            project(&mut harness, &mut state, projection.clone());
            assert!(semantics::Target::SharedFoldersFixture(stale.clone()).resolve(&state).is_none());
            assert_eq!(update(&mut state, Message::SharedFoldersFixture(sf::Message::Activate(stale))).units(), 0);
            assert!(state.shared_folders_fixture_intents.is_empty());
            project(&mut harness, &mut state, older);
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &projection);
            let mut foreign = projection.clone();
            foreign.scope.controller = OpaqueId::new();
            foreign.scope.account_id = "d".repeat(64);
            foreign.revision += 100;
            project(&mut harness, &mut state, foreign);
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &projection);

            // Mount this one long-directory flow under the actual Files header/tabs.
            // The test-only bridge keeps exact synthetic scope; no real Runtime is fabricated.
            state.files_pane = FilesPane::SharedFolders;
            harness.render_view = super::view;
            harness.dispatch(&mut state, Message::Resized(520.0));
            harness.settle(&mut state);
            // The compact shell names Files semantically; the selected pane is
            // its visible heading, so it does not repeat a second Files title.
            assert!(observe_view(&mut harness, &state).groups.iter().any(|(label, _)| label == "Files"));
            for label in ["Folder sync", "Send files", "App folders", "Shared folders"] {
                let probe = harness.inspect(&state);
                let bounds = probe.texts.iter().find(|(value, _)| value == label).unwrap().1;
                unified_visible(bounds, Rectangle::with_size(harness.size), label);
            }
            // Fake owner supplies observations only. It never opens a root, destination, session or Provider.
            focus(&mut harness, &state, &browse);
            activate(&mut harness, &mut state, &browse, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::Browse(available_key.clone()));
            let listing_id = OpaqueId::new();
            let copy_id = OpaqueId::new();
            let long_copy_name = format!("Project notes-{}.txt", "extended-".repeat(10));
            projection.revision += 1;
            projection.screen = sf::Screen::Browse(sf::Listing {
                id: listing_id, share: available_key.clone(), name: "Reference documents".into(),
                device_name: "Studio laptop".into(), directory_handle: "root".into(), parent: None,
                state: sf::CatalogState::Ready,
                entries: std::iter::once(FolderEntry { handle: "readme".into(), name: long_copy_name.clone(),
                    directory: false, size: None }).chain((1..8).map(|index| FolderEntry {
                        handle: format!("reference-{index}"), name: format!("Reference document {index}.txt"),
                        directory: false, size: Some(index * 128),
                    })).collect(),
                next_cursor: None, back_available: false, refresh_available: true, browse_available: true,
                save_copy_available: false,
                copy: Some(sf::CopyPresentation { id: copy_id, file_name: long_copy_name,
                    phase: sf::CopyPhase::Receiving { bytes: 17, total: None }, cleanup_pending: false, cancel_available: true }),
            });
            project(&mut harness, &mut state, projection.clone());
            let back = sf::Control::Back(listing_id);
            let cancel_copy = sf::Control::CancelCopy(copy_id);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&back).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().dismiss().is_none());
            assert_focus(&mut harness, &state, &cancel_copy, false);
            let view = observe_view(&mut harness, &state);
            assert!(view.controls.iter().any(|entry| entry.0 == id(&state, &back) && !entry.2));
            let save = id(&state, &sf::Control::Entry(listing_id, "readme".into()));
            assert!(view.controls.iter().any(|entry| entry.0 == save && !entry.2));
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value.starts_with("Saved to") || value.starts_with("Saved ·")));
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y.abs() <= 0.5,
                "initial active-copy feedback requires no manual reveal or directory scroll");
            let receiving_strip = assert_copy_strip(&mut harness, &state, &cancel_copy, &back, "Copying: 17 bytes received");
            files_render_capture(&mut harness, &state, 1, "shared-folders-mounted-partial-copy-light-520x480.rgba");
            // Progress on the same route must not steal the user's current control.
            projection.revision += 1;
            if let sf::Screen::Browse(listing) = &mut projection.screen {
                listing.copy.as_mut().unwrap().phase = sf::CopyPhase::Receiving { bytes: 19, total: None };
            }
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &cancel_copy, false);
            assert_copy_strip(&mut harness, &state, &cancel_copy, &back, "Copying: 19 bytes received");
            activate(&mut harness, &mut state, &cancel_copy, key::Named::Space);
            assert_intent(&state, &projection, sf::Operation::CancelCopy {
                listing: listing_id, copy: copy_id, share: available_key.clone(),
            });
            projection.revision += 1;
            if let sf::Screen::Browse(listing) = &mut projection.screen {
                let copy = listing.copy.as_mut().unwrap();
                copy.phase = sf::CopyPhase::Cancelling;
                copy.cleanup_pending = true;
                copy.cancel_available = false;
            }
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&back).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().dismiss().is_none());
            assert_copy_strip(&mut harness, &state, &cancel_copy, &back, "Finishing cleanup...");
            let cleanup = observe_view(&mut harness, &state);
            assert!(cleanup.controls.iter().any(|entry| entry.0 == id(&state, &cancel_copy) && !entry.2));
            // Only the original owner's explicit joined observation can enable Back.
            projection.revision += 1;
            if let sf::Screen::Browse(listing) = &mut projection.screen {
                let copy = listing.copy.as_mut().unwrap();
                copy.phase = sf::CopyPhase::Failed(sf::Issue::Cancelled);
                copy.cleanup_pending = false;
                listing.back_available = true;
            }
            project(&mut harness, &mut state, projection.clone());
            focus(&mut harness, &state, &back);
            activate(&mut harness, &mut state, &back, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::LeaveBrowser { listing: listing_id, share: available_key.clone() });
            projection.revision += 1;
            projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &browse, true);

            // Return to component rendering for the remaining review and cleanup snapshots.
            harness.render_view = render;
            harness.settle(&mut state);
            // Explicit owner review; Cancel returns to the exact original Share folder launcher.
            focus(&mut harness, &state, &sf::Control::Choose);
            activate(&mut harness, &mut state, &sf::Control::Choose, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ChooseFolder);
            let review_id = OpaqueId::new();
            let review_key = key("selected-review", "b");
            let reviewed_access = access(true, true);
            projection.revision += 1;
            projection.screen = sf::Screen::Review(sf::Review { additions: None,
                id: review_id, key: review_key.clone(), name: "Selected reference archive".into(),
                local_path: "/owned/shared-folder-fixture/a-long-local-folder-selection-kept-private/reference-archive".into(),
                recipients: sf::AccessSummary::Checking, purpose: sf::ReviewPurpose::StartSharing,
                access: None, phase: sf::ExportPhase::Opening,
                start_available: false, cancel_available: true,
            });
            project(&mut harness, &mut state, projection.clone());
            assert_text_visible(&mut harness, &state, "Checking access...");
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(review_id)).is_none());
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.recipients = sf::AccessSummary::Unavailable(sf::Issue::Changed);
                review.phase = sf::ExportPhase::Failed(sf::Issue::Changed);
            }
            project(&mut harness, &mut state, projection.clone());
            assert_text_visible(&mut harness, &state, "Access changed. Current permissions could not be confirmed.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "You · Read-only"
                || value.starts_with("Alex (") || value == "No accounts have confirmed access."));
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(review_id)).is_none());
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.recipients = reviewed_access.clone(); review.phase = sf::ExportPhase::Ready;
                review.start_available = true;
            }
            project(&mut harness, &mut state, projection.clone());
            let cancel = sf::Control::CancelReview(review_id);
            assert_focus(&mut harness, &state, &cancel, false);
            let view = observe_view(&mut harness, &state);
            let start = id(&state, &sf::Control::Start(review_id));
            assert!(view.controls.iter().any(|entry| entry.0 == start && entry.2));
            assert_text_visible(&mut harness, &state, "Review folder sharing");
            assert_text_visible(&mut harness, &state, "Read-only · This share cannot accept edits");
            assert_text_visible(&mut harness, &state, "Access");
            assert_text_visible(&mut harness, &state, "This access applies when sharing starts.");
            assert_text_visible(&mut harness, &state, "You · Read-only");
            let probe = harness.inspect(&state);
            let access_label = probe.texts.iter().find(|(value, _)| value == "Access").unwrap().1;
            let access_notice = probe.texts.iter().find(|(value, _)| value == "This access applies when sharing starts.").unwrap().1;
            let access_rows: Vec<_> = probe.texts.iter().filter(|(value, _)| value.starts_with("Alex (")).collect();
            assert_eq!(access_rows.len(), 2, "each same-named account remains independently identifiable");
            assert_ne!(access_rows[0].0.split(" · ").next(), access_rows[1].0.split(" · ").next());
            assert!(access_rows.iter().any(|(value, _)| value.ends_with(" · Read-only"))
                && access_rows.iter().any(|(value, _)| value.ends_with(" · No access")),
                "effective rights, not a connected status or requested group write grant, determine each row");
            for (value, _) in &access_rows { assert_full_text_horizontal(&mut harness, &state, value); }
            let (body, content, _) = view.scrolls[0];
            let sf::Screen::Review(review) = &projection.screen else { panic!("expected original review"); };
            let path_text = format!("Local folder: {}", review.local_path);
            let path = probe.texts.iter().find(|(value, _)| value == &path_text).unwrap().1;
            assert!(path.y + path.height <= access_label.y + 0.5,
                "selected root precedes the access decision");
            assert!(access_label.y + access_label.height <= access_notice.y + 0.5);
            let legal_note = probe.texts.iter().find(|(value, _)| value ==
                "Only Start sharing makes this selected folder available. Opening it elsewhere does not start synchronization.").unwrap().1;
            for (_, bounds) in access_rows {
                assert!(bounds.y >= access_notice.y + access_notice.height - 0.5
                    && bounds.y + bounds.height <= legal_note.y + 0.5
                    && bounds.y + bounds.height <= content.y + content.height + 0.5,
                    "complete effective rows precede the legal note and remain in scroll content");
            }
            review_details(&mut harness, &state, review_id, &review_key, false);
            for action in [id(&state, &cancel), start] {
                let bounds = view.controls.iter().find(|entry| entry.0 == action).unwrap().5;
                unified_visible(bounds, Rectangle::with_size(harness.size), "fixed review decision");
                assert!(bounds.y >= body.y + body.height - 0.5);
            }
            files_render_capture(&mut harness, &state, 1, "shared-folders-private-review-light-520x480.rgba");
            // Real traversal from the owner-selected Cancel reaches the same local disclosure node.
            let before_disclosure = projection.clone();
            let before_intents = state.shared_folders_fixture_intents.clone();
            let original_review = projection.screen.clone();
            let disclosure = sf::Control::ReviewDetails(review_id, review_key.clone());
            let disclosure_id = id(&state, &disclosure);
            tab_to_review_details(&mut harness, &state, &disclosure);
            activate(&mut harness, &mut state, &disclosure, key::Named::Enter);
            assert!(state.shared_folders_fixture.as_ref().unwrap().review_expanded(review_id, &review_key));
            assert_focus(&mut harness, &state, &disclosure, true);
            review_details(&mut harness, &state, review_id, &review_key, true);
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &before_disclosure);
            assert_eq!(state.shared_folders_fixture_intents, before_intents);

            // Only the viewport changes: no re-focus, reveal task or selection replacement masks resizing.
            for size in [Size::new(1280.0, 720.0), Size::new(520.0, 480.0)] {
                harness.size = size;
                harness.settle(&mut state);
                assert_eq!(id(&state, &disclosure), disclosure_id);
                assert_focus(&mut harness, &state, &disclosure, true);
                review_details(&mut harness, &state, review_id, &review_key, true);
            }
            let queued_before_observation = state.shared_folders_fixture.as_ref().unwrap().target(&disclosure).unwrap();
            projection.revision += 1;
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().review_expanded(review_id, &review_key));
            assert_eq!(id(&state, &disclosure), disclosure_id);
            assert_focus(&mut harness, &state, &disclosure, true);
            review_details(&mut harness, &state, review_id, &review_key, true);
            reject_review_target(&mut state, queued_before_observation, &projection, &before_intents);
            activate(&mut harness, &mut state, &disclosure, key::Named::Space);
            assert!(!state.shared_folders_fixture.as_ref().unwrap().review_expanded(review_id, &review_key));
            assert_eq!(id(&state, &disclosure), disclosure_id);
            assert_focus(&mut harness, &state, &disclosure, true);
            review_details(&mut harness, &state, review_id, &review_key, false);
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &projection);
            assert_eq!(state.shared_folders_fixture_intents, before_intents);

            // An actual new review resets disclosure and revokes the old queued toggle.
            activate(&mut harness, &mut state, &disclosure, key::Named::Enter);
            let queued_old_review = state.shared_folders_fixture.as_ref().unwrap().target(&disclosure).unwrap();
            let replacement_id = OpaqueId::new();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen { review.id = replacement_id; }
            project(&mut harness, &mut state, projection.clone());
            let replacement = sf::Control::ReviewDetails(replacement_id, review_key.clone());
            assert!(!state.shared_folders_fixture.as_ref().unwrap().review_expanded(replacement_id, &review_key));
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(replacement_id), false);
            review_details(&mut harness, &state, replacement_id, &review_key, false);
            reject_review_target(&mut state, queued_old_review, &projection, &before_intents);
            tab_to_review_details(&mut harness, &state, &replacement);
            activate(&mut harness, &mut state, &replacement, key::Named::Enter);
            assert!(state.shared_folders_fixture.as_ref().unwrap().review_expanded(replacement_id, &review_key));
            let queued_old_key = state.shared_folders_fixture.as_ref().unwrap().target(&replacement).unwrap();
            let mut changed_key = review_key.clone();
            changed_key.resource.resource_id.push_str("/changed");
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen { review.key = changed_key.clone(); }
            project(&mut harness, &mut state, projection.clone());
            assert!(!state.shared_folders_fixture.as_ref().unwrap().review_expanded(replacement_id, &changed_key));
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(replacement_id), false);
            review_details(&mut harness, &state, replacement_id, &changed_key, false);
            reject_review_target(&mut state, queued_old_key, &projection, &before_intents);

            let mut foreign_review = projection.clone();
            foreign_review.scope.controller = OpaqueId::new();
            foreign_review.revision += 100;
            let foreign_target = sf::State::new(foreign_review.clone()).target(
                &sf::Control::ReviewDetails(replacement_id, changed_key)).unwrap();
            project(&mut harness, &mut state, foreign_review);
            reject_review_target(&mut state, foreign_target, &projection, &before_intents);
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(replacement_id), false);

            // Restore the original owner review so the original Cancel/launcher-return proof remains exact.
            projection.revision += 1;
            projection.screen = original_review;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &cancel, false);
            assert!(!state.shared_folders_fixture.as_ref().unwrap().review_expanded(review_id, &review_key));
            assert_eq!(state.shared_folders_fixture_intents, before_intents);
            activate(&mut harness, &mut state, &cancel, key::Named::Space);
            assert_intent(&state, &projection, sf::Operation::CancelReview { review: review_id, share: review_key });
            projection.revision += 1;
            projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::Choose, false);

            // If the original row disappears, return only to this controller's eligible Refresh.
            focus(&mut harness, &state, &browse);
            activate(&mut harness, &mut state, &browse, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::Browse(available_key.clone()));
            let removed_listing = OpaqueId::new();
            projection.revision += 1;
            projection.screen = sf::Screen::Browse(sf::Listing {
                id: removed_listing, share: available_key.clone(), name: "Reference documents".into(),
                device_name: "Studio laptop".into(), directory_handle: "root".into(), parent: None,
                state: sf::CatalogState::Ready,
                entries: vec![
                    FolderEntry { handle: "overview".into(), name: "Project overview.txt".into(), directory: false, size: Some(512) },
                    FolderEntry { handle: "schedule".into(), name: "Review schedule.txt".into(), directory: false, size: Some(1024) },
                    FolderEntry { handle: "references".into(), name: "Reference list.txt".into(), directory: false, size: Some(2048) },
                    FolderEntry { handle: "chapter".into(), name: "Chapter drafts".into(), directory: true, size: None },
                ],
                next_cursor: None, back_available: true, refresh_available: true, browse_available: true,
                save_copy_available: false, copy: None,
            });
            project(&mut harness, &mut state, projection.clone());
            let removed_back = sf::Control::Back(removed_listing);
            assert_focus(&mut harness, &state, &removed_back, false);
            // A directory change keeps this session ID, but enters a new route.
            let child = sf::Control::Entry(removed_listing, "chapter".into());
            focus(&mut harness, &state, &child);
            assert_focus(&mut harness, &state, &child, true);
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y > 0.5,
                "child entry begins below the viewport; route reset must be observable");
            activate(&mut harness, &mut state, &child, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::List {
                listing: removed_listing, share: available_key.clone(), directory: "chapter".into(), cursor: None,
            });
            projection.revision += 1;
            if let sf::Screen::Browse(listing) = &mut projection.screen {
                listing.directory_handle = "chapter".into();
                listing.name = "Chapter drafts".into();
                listing.parent = Some(("Reference documents".into(), "root".into()));
                // Keep enough content to overflow: zero offset must not come from a short empty list.
                listing.entries.retain(|entry| !entry.directory);
            }
            project(&mut harness, &mut state, projection.clone());
            let parent = sf::Control::Parent(removed_listing);
            assert_focus(&mut harness, &state, &parent, true);
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y.abs() <= 0.5,
                "new child directory starts at its heading");
            assert_text_visible(&mut harness, &state, "Chapter drafts");
            activate(&mut harness, &mut state, &parent, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::List {
                listing: removed_listing, share: available_key.clone(), directory: "root".into(), cursor: None,
            });
            projection.revision += 1;
            if let sf::Screen::Browse(listing) = &mut projection.screen {
                listing.directory_handle = "root".into();
                listing.name = "Reference documents".into();
                listing.parent = None;
            }
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &removed_back, false);
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y.abs() <= 0.5,
                "return to the parent directory starts at its heading");
            assert_text_visible(&mut harness, &state, "Reference documents");
            activate(&mut harness, &mut state, &removed_back, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::LeaveBrowser {
                listing: removed_listing, share: available_key.clone(),
            });
            projection.revision += 1;
            projection.screen = sf::Screen::Overview;
            projection.available.clear();
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::Refresh, false);

            // The eligible revision-only failure names registration, and the real Refresh
            // control still emits the original scope/revision-qualified explicit intent.
            projection.revision += 1;
            projection.catalog = sf::CatalogState::Failed(sf::Issue::RegistrationChanged);
            projection.refresh_available = true;
            project(&mut harness, &mut state, projection.clone());
            assert_text_visible(&mut harness, &state, "Shared folders needs to reconnect.");
            assert_text_visible(&mut harness, &state, "Use Refresh to reconnect.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "This folder or file changed."));
            let before_reconnect_refresh = state.shared_folders_fixture_intents.len();
            activate(&mut harness, &mut state, &sf::Control::Refresh, key::Named::Enter);
            assert_eq!(state.shared_folders_fixture_intents.len(), before_reconnect_refresh + 1,
                "explicit reconnect Refresh emits exactly one admitted intent");
            assert_intent(&state, &projection, sf::Operation::Refresh);

            // A stopped projection is not successful cleanup without both actual owner observations.
            state.theme_mode = ThemeMode::Dark;
            projection.revision += 1;
            projection.catalog = sf::CatalogState::Failed(sf::Issue::PermissionLost);
            projection.available.clear();
            projection.own[0].phase = sf::ExportPhase::Stopped;
            projection.own[0].cleanup_pending = false;
            projection.own[0].io_joined = false;
            projection.own[0].provider_outputs_settled = true;
            projection.own[0].stop_available = false;
            project(&mut harness, &mut state, projection.clone());
            assert_text_visible(&mut harness, &state, "Cleanup pending");
            assert_text_visible(&mut harness, &state, "Access to this folder is no longer available.");
            let view = observe_view(&mut harness, &state);
            assert!(view.controls.iter().any(|entry| entry.0 == id(&state, &stop) && !entry.2));
            files_render_capture(&mut harness, &state, 1, "shared-folders-private-cleanup-error-dark-520x480.rgba");
            // Render the actual workspace cleanup widget with the fixed safe
            // error that the original owner's pending join now supplies.
            let prior_size = harness.size;
            let cleanup_error = "Shared-folder host cleanup is still pending: the operation is unavailable. Keep Centeral open.";
            shared_folders_app::render_fixture_cleanup_error(&mut state, Some(cleanup_error));
            harness.size = Size::new(520.0, 480.0);
            harness.render_view = render_cleanup;
            harness.settle(&mut state);
            let cleanup_probe = harness.inspect(&state);
            let cleanup_body = harness.with_ui(&state, |ui, renderer| {
                let mut probe = ViewProbe {
                    body_id: Some(Id::new("workspace-cleanup-details")), ..ViewProbe::default()
                };
                ui.operate(renderer, &mut probe);
                assert_eq!(probe.scrolls.len(), 1, "the actual workspace cleanup body");
                probe.scrolls[0]
            });
            let expected_error = format!("Shared folders: {cleanup_error}");
            let bounds = cleanup_probe.texts.iter().find(|(value, _)| value == &expected_error)
                .expect("full actual cleanup failure").1;
            unified_visible(Rectangle { x: bounds.x - cleanup_body.2.x,
                y: bounds.y - cleanup_body.2.y, ..bounds }, cleanup_body.0, &expected_error);
            for expected in ["Finishing workspace tasks", "Waiting for cleanup…"] {
                let bounds = cleanup_probe.texts.iter().find(|(value, _)| value == expected)
                    .unwrap_or_else(|| panic!("missing cleanup control: {expected}")).1;
                unified_visible(bounds, Rectangle {
                    x: 0.0, y: 0.0, width: harness.size.width, height: harness.size.height,
                }, expected);
            }
            files_render_capture(&mut harness, &state, 1, "shared-folders-owner-cleanup-feedback-dark-520x480.rgba");
            shared_folders_app::render_fixture_cleanup_error(&mut state, None);
            harness.size = prior_size;
            harness.render_view = render;
            harness.settle(&mut state);
            for catalog in [sf::CatalogState::Loading, sf::CatalogState::Failed(sf::Issue::Io)] {
                projection.revision += 1;
                projection.catalog = catalog;
                projection.own.clear();
                project(&mut harness, &mut state, projection.clone());
                assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "No folders are shared from this device."
                    || value == "No shared folders are currently available to this account." || value == "This folder is empty."));
            }
            // A separate synthetic terminal observation tests long committed metadata only.
            // It is not a destination receipt or an additional operation/worker claim.
            harness.render_view = super::view;
            harness.settle(&mut state);
            let completed_listing = OpaqueId::new();
            let completed_copy = OpaqueId::new();
            let terminal_name = format!("Project notes-{}.txt", "extended-".repeat(26));
            let terminal_destination = format!("/owned/shared-folder-fixture/{}/copy.txt", "long-component/".repeat(140));
            projection.revision += 1;
            projection.catalog = sf::CatalogState::Ready;
            projection.screen = sf::Screen::Browse(sf::Listing {
                id: completed_listing, share: available_key.clone(), name: "Reference documents".into(),
                device_name: "Studio laptop".into(), directory_handle: "root".into(), parent: None,
                state: sf::CatalogState::Ready,
                entries: vec![FolderEntry { handle: "completed-reference".into(), name: terminal_name.clone(), directory: false, size: Some(4096) }],
                next_cursor: None, back_available: true, refresh_available: true, browse_available: true,
                save_copy_available: false,
                copy: Some(sf::CopyPresentation { id: completed_copy, file_name: terminal_name,
                    phase: sf::CopyPhase::Committed { destination: terminal_destination, bytes: 4096, sha256: "0".repeat(64) },
                    cleanup_pending: false, cancel_available: false }),
            });
            project(&mut harness, &mut state, projection.clone());
            let completed_back = sf::Control::Back(completed_listing);
            assert_focus(&mut harness, &state, &completed_back, false);
            let terminal_strip = assert_copy_strip(&mut harness, &state, &sf::Control::CancelCopy(completed_copy),
                &completed_back, "Saved · 4096 bytes");
            assert!(terminal_strip.height <= receiving_strip.height + 0.5,
                "longer filename and long destination must not enlarge the pinned summary");
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::CancelCopy(completed_copy)).is_none());
            assert_eq!(state.shared_folders_fixture_intents.len(), 10,
                "only two Browse/Back pairs, child/parent List, Choose, Cancel review, Cancel copy and reconnect Refresh were emitted");
            assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.pending_operation.is_none());

            // Continue the SAME real-widget fixture with exact policy-owner observations.
            // No Controller, publication or filesystem authority is fabricated by these projections.
            harness.render_view = render;
            harness.size = Size::new(520.0, 480.0);
            state.theme_mode = ThemeMode::Light;
            let read = FolderRights { read: true, write: false };
            let no_access = FolderRights { read: false, write: false };
            let local_principal = FolderPrincipal::Account { account: "a".repeat(64) };
            let family_principal = FolderPrincipal::Group { group_id: "fixture-family".into() };
            let stale_principal = FolderPrincipal::Account { account: "f".repeat(64) };
            let original_policy = FolderPolicy { version: 1, ceiling: no_access,
                grants: vec![
                    FolderGrant { principal: family_principal.clone(), rights: FolderRights { read: true, write: true } },
                    FolderGrant { principal: stale_principal.clone(), rights: no_access },
                ] };
            original_policy.validate().unwrap();
            let choices = sf::AccessChoices { policy: original_policy.clone(),
                options: vec![
                    sf::AccessOption { principal: local_principal.clone(), display_name: None,
                        is_local: true, add_available: true },
                    sf::AccessOption { principal: family_principal.clone(), display_name: Some("Family".into()),
                        is_local: false, add_available: true },
                    sf::AccessOption { principal: stale_principal.clone(), display_name: Some("Former member".into()),
                        is_local: false, add_available: false },
                ], preview_available: true, requested_write_retained: true };
            projection.revision += 1;
            projection.catalog = sf::CatalogState::Ready;
            projection.screen = sf::Screen::Overview;
            projection.own = vec![sf::OwnShare { additions: None, upload_cleanup: None, key: own_key.clone(), name: "Project photos".into(),
                local_path: "/owned/shared-folder-fixture/selected-project-photos".into(),
                recipients: access(false, true), phase: sf::ExportPhase::Sharing, cleanup_pending: false,
                io_joined: false, provider_outputs_settled: true, notification_pending: false, announcement_incomplete: false,
                stop_available: true, manage_access_available: true }];
            project(&mut harness, &mut state, projection.clone());
            focus(&mut harness, &state, &sf::Control::Choose);
            activate(&mut harness, &mut state, &sf::Control::Choose, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ChooseFolder);
            let editing_id = OpaqueId::new();
            let editing_key = key("initial-access-review", "b");
            let mut denied_access = access(true, true);
            if let sf::AccessSummary::Current(snapshot) = &mut denied_access {
                for account in &mut snapshot.accounts { account.rights.effective = no_access; }
            }
            projection.revision += 1;
            projection.screen = sf::Screen::Review(sf::Review { additions: None, id: editing_id, key: editing_key.clone(),
                name: "Selected archive".into(), local_path: "/owned/shared-folder-fixture/selected-archive".into(),
                recipients: denied_access, purpose: sf::ReviewPurpose::StartSharing, access: Some(choices.clone()),
                phase: sf::ExportPhase::Ready, start_available: true, cancel_available: true });
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(editing_id), false);
            let change = sf::Control::ChangeAccess(editing_id);
            tab_to_access(&mut harness, &state, &change, true);
            let local_intents = state.shared_folders_fixture_intents.clone();
            activate(&mut harness, &mut state, &change, key::Named::Enter);
            let master = sf::Control::AccessEnabled(editing_id);
            assert_focus(&mut harness, &state, &master, true);
            assert_eq!(draft(&state), original_policy, "opening the editor does not enable NoAccess or drop stale grants");
            assert_access_checkbox(&mut harness, &state, &master, false);
            assert_text_visible(&mut harness, &state, "Allow read-only access");
            assert_access_footer(&mut harness, &state,
                &[sf::Control::CancelAccessEdit(editing_id), sf::Control::PreviewAccess(editing_id)]);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(editing_id)).is_none());
            assert_eq!(state.shared_folders_fixture_intents, local_intents);
            let selection = harness.inspect(&state);
            let selection_view = observe_view(&mut harness, &state);
            let (selection_viewport, _, selection_offset) = selection_view.scrolls[0];
            let selection_text = |expected: &str| selection.texts.iter()
                .find(|(value, _)| value == expected).unwrap().1;
            let off_notice = selection_text("Access is off for everyone. Selecting a rule does not turn access on.");
            let retained_help = selection_text("Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.");
            let group_help = selection_text("An allowed group includes eligible current and future members, still limited by their device and resource permissions.");
            let folder_heading = selection_text("Folder permissions");
            let audience_heading = selection_text("Accounts and groups");
            let combined_rules = selection_text("Any selected rule may allow access.");
            let master_bounds = selection_view.controls.iter().find(|entry| entry.0 == id(&state, &master)).unwrap().5;
            assert!(folder_heading.y + folder_heading.height <= master_bounds.y + 0.5
                && master_bounds.y + master_bounds.height <= off_notice.y + 0.5
                && off_notice.y + off_notice.height <= audience_heading.y + 0.5,
                "the folder limit and adjacent Off consequence precede the distinct audience rules");
            assert_text_visible(&mut harness, &state, "Folder permissions");
            assert_text_visible(&mut harness, &state, "Accounts and groups");
            assert_text_visible(&mut harness, &state, "Access is off for everyone. Selecting a rule does not turn access on.");
            for principal in [&local_principal, &family_principal, &stale_principal] {
                let control = sf::Control::AccessPrincipal(editing_id, principal.clone());
                let bounds = selection_view.controls.iter().find(|entry| entry.0 == id(&state, &control)).unwrap().5;
                unified_visible(Rectangle { x: bounds.x - selection_offset.x, y: bounds.y - selection_offset.y, ..bounds },
                    selection_viewport, "the actual named choice is visible before explanatory help");
                assert!(off_notice.y + off_notice.height <= bounds.y + 0.5
                    && audience_heading.y + audience_heading.height <= bounds.y + 0.5
                    && combined_rules.y + combined_rules.height <= bounds.y + 0.5
                    && bounds.y + bounds.height <= retained_help.y + 0.5,
                    "named choices follow their audience heading and combined-rule aid, before retained-edit help");
            }
            let unavailable_notice = selection_text("This rule is no longer eligible. You can remove it; it cannot be added again now.");
            let stale_bounds = selection_view.controls.iter().find(|entry|
                entry.0 == id(&state, &sf::Control::AccessPrincipal(editing_id, stale_principal.clone()))).unwrap().5;
            assert!(stale_bounds.y + stale_bounds.height <= unavailable_notice.y + 0.5
                && unavailable_notice.y + unavailable_notice.height <= retained_help.y + 0.5,
                "unavailable-rule consequence stays with its own named action");
            assert_text_visible(&mut harness, &state, "This rule is no longer eligible. You can remove it; it cannot be added again now.");
            assert!(retained_help.y + retained_help.height <= group_help.y + 0.5,
                "the complete longer group explanation follows the choices and retained-edit note");
            assert_full_text_horizontal(&mut harness, &state, "An allowed group includes eligible current and future members, still limited by their device and resource permissions.");
            files_render_capture(&mut harness, &state, 1, "shared-folders-access-selection-light-520x480.rgba");

            // A late capability loss cannot trap the user in a local editor or admit a stale Preview.
            let stale_preview = state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::PreviewAccess(editing_id)).unwrap();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.access.as_mut().unwrap().preview_available = false;
            }
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&master).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::PreviewAccess(editing_id)).is_none());
            reject_review_target(&mut state, stale_preview, &projection, &local_intents);
            let cancel_edit = sf::Control::CancelAccessEdit(editing_id);
            tab_to_access(&mut harness, &state, &cancel_edit, false);
            activate(&mut harness, &mut state, &cancel_edit, key::Named::Space);
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(editing_id), false);
            assert_eq!(state.shared_folders_fixture_intents, local_intents);
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.access.as_mut().unwrap().preview_available = true;
            }
            project(&mut harness, &mut state, projection.clone());
            tab_to_access(&mut harness, &state, &change, true);
            activate(&mut harness, &mut state, &change, key::Named::Enter);
            assert_eq!(draft(&state), original_policy);
            let before_toggle = state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::PreviewAccess(editing_id)).unwrap();
            activate(&mut harness, &mut state, &master, key::Named::Space);
            assert_access_checkbox(&mut harness, &state, &master, true);
            assert_focus(&mut harness, &state, &master, true);
            assert!(draft(&state).grants.iter().any(|grant| grant.rights.write),
                "unrelated read choices preserve the original requested write grants");
            reject_review_target(&mut state, before_toggle, &projection, &local_intents);
            let remove_stale = sf::Control::AccessPrincipal(editing_id, stale_principal.clone());
            tab_to_access(&mut harness, &state, &remove_stale, true);
            let view = observe_view(&mut harness, &state);
            assert!(view.controls.iter().any(|entry| entry.0 == id(&state, &remove_stale)
                && entry.1 == "Remove unavailable rule for Account · Former member" && entry.2));
            activate(&mut harness, &mut state, &remove_stale, key::Named::Enter);
            assert!(!draft(&state).grants.iter().any(|grant| grant.principal == stale_principal));
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&remove_stale).is_none());
            assert_focus(&mut harness, &state, &sf::Control::PreviewAccess(editing_id), false);
            assert_eq!(state.shared_folders_fixture_intents, local_intents);
            let previewed_policy = draft(&state);
            assert!(previewed_policy.grants.iter().any(|grant| grant.principal == family_principal && grant.rights.write),
                "Preview must preserve unedited requested write rights, despite read-only effective access");
            activate(&mut harness, &mut state, &sf::Control::PreviewAccess(editing_id), key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::PreviewAccess {
                review: editing_id, share: editing_key.clone(), policy: previewed_policy.clone() });
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::PreviewAccess(editing_id)).is_none());
            assert!(!state.shared_folders_fixture_intents.iter().any(|intent| matches!(intent.operation,
                sf::Operation::Start { .. } | sf::Operation::ApplyAccess { .. })));
            let start_preview_id = OpaqueId::new();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.id = start_preview_id; review.recipients = access(true, true);
                review.access.as_mut().unwrap().policy = previewed_policy.clone();
            }
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(start_preview_id), false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(start_preview_id)).is_some());
            assert_text_visible(&mut harness, &state,
                "Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.");
            activate(&mut harness, &mut state, &sf::Control::CancelReview(start_preview_id), key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CancelReview { review: start_preview_id, share: editing_key });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::Choose, false);

            // Active-share editing keeps the original export alive and applies only a retained Preview.
            let manage = sf::Control::ManageAccess(own_key.clone());
            focus(&mut harness, &state, &manage);
            activate(&mut harness, &mut state, &manage, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ManageAccess(own_key.clone()));
            let manage_id = OpaqueId::new();
            let access_editor = OpaqueId::new();
            projection.revision += 1;
            let mut manage_choices = choices.clone(); manage_choices.policy = previewed_policy.clone();
            projection.screen = sf::Screen::Review(sf::Review { additions: None, id: manage_id, key: own_key.clone(),
                name: "Project photos".into(), local_path: projection.own[0].local_path.clone(),
                recipients: access(false, true), purpose: sf::ReviewPurpose::ManageAccess {
                    editor: access_editor, preview: None, recovery: false, apply_available: false }, access: Some(manage_choices.clone()),
                phase: sf::ExportPhase::Ready, start_available: false, cancel_available: true });
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::AccessEnabled(manage_id), true);
            assert_eq!(draft(&state), previewed_policy);
            assert_access_footer(&mut harness, &state,
                &[sf::Control::CancelReview(manage_id), sf::Control::PreviewAccess(manage_id)]);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::CancelAccessEdit(manage_id)).is_none());
            let local = sf::Control::AccessPrincipal(manage_id, local_principal.clone());
            tab_to_access(&mut harness, &state, &local, true);
            activate(&mut harness, &mut state, &local, key::Named::Space);
            assert_access_checkbox(&mut harness, &state, &local, true);
            assert_focus(&mut harness, &state, &local, true);
            let managed_policy = draft(&state);
            tab_to_access(&mut harness, &state, &sf::Control::PreviewAccess(manage_id), false);
            activate(&mut harness, &mut state, &sf::Control::PreviewAccess(manage_id), key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::PreviewAccess {
                review: manage_id, share: own_key.clone(), policy: managed_policy.clone() });
            let managed_preview_id = OpaqueId::new();
            let preview_token = OpaqueId::new();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.id = managed_preview_id; review.recipients = access(true, true);
                review.purpose = sf::ReviewPurpose::ManageAccess { editor: access_editor, preview: Some(preview_token), recovery: false, apply_available: true };
                review.access.as_mut().unwrap().policy = managed_policy.clone();
            }
            project(&mut harness, &mut state, projection.clone());
            let apply = sf::Control::ApplyAccess(managed_preview_id, preview_token);
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(managed_preview_id), false);
            assert_access_footer(&mut harness, &state, &[sf::Control::CancelReview(managed_preview_id), apply.clone()]);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(managed_preview_id)).is_none());
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value ==
                "This access applies only after you choose Apply access."));
            tab_to_access(&mut harness, &state, &apply, false);
            assert_text_visible(&mut harness, &state,
                "Applying access changes ends current folder transfers. Copies already saved remain on their devices.");
            let preview_view = harness.inspect(&state);
            let preview_text = |expected: &str| preview_view.texts.iter()
                .find(|(value, _)| value == expected).unwrap().1;
            let apply_warning = preview_text("Applying access changes ends current folder transfers. Copies already saved remain on their devices.");
            let access_notice = preview_text("This access applies only after you choose Apply access.");
            let retained_help = preview_text("Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.");
            assert!(apply_warning.y + apply_warning.height <= access_notice.y + 0.5,
                "the Apply interruption warning stays primary before the effective-rights summary");
            for (_, bounds) in preview_view.texts.iter().filter(|(value, _)|
                value.starts_with("You · ") || value.starts_with("Alex (")) {
                assert!(bounds.y + bounds.height <= retained_help.y + 0.5,
                    "actual named effective rights precede retained-edit help");
            }
            assert_eq!(preview_view.texts.iter().filter(|(value, _)|
                value.starts_with("You · ") || value.starts_with("Alex (")).count(), 3,
                "the current three-account fixture is actually checked");
            assert!(!preview_view.texts.iter().any(|(value, _)| value.starts_with("Existing access stays in effect")));
            files_render_capture(&mut harness, &state, 1, "shared-folders-access-preview-light-520x480.rgba");
            let queued_apply = state.shared_folders_fixture.as_ref().unwrap().target(&apply).unwrap();
            activate(&mut harness, &mut state, &apply, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ApplyAccess {
                review: managed_preview_id, share: own_key.clone(), preview: preview_token });
            let applied_intents = state.shared_folders_fixture_intents.clone();
            reject_review_target(&mut state, queued_apply, &projection, &applied_intents);

            // A changed policy yields explicit Get/review recovery, never automatic rebase or Apply.
            let recovery_id = OpaqueId::new();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.id = recovery_id; review.recipients = sf::AccessSummary::Unavailable(sf::Issue::Changed);
                review.purpose = sf::ReviewPurpose::ManageAccess { editor: access_editor, preview: None, recovery: true, apply_available: false };
                review.phase = sf::ExportPhase::Failed(sf::Issue::Changed);
                review.access.as_mut().unwrap().preview_available = false;
            }
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::CancelReview(recovery_id), false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::ChangeAccess(recovery_id)).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&apply).is_none());
            let reload = sf::Control::ReloadAccess(recovery_id);
            assert_access_footer(&mut harness, &state, &[sf::Control::CancelReview(recovery_id), reload.clone()]);
            assert_text_visible(&mut harness, &state, "Current access could not be confirmed. Review it again before applying.");
            assert_eq!(state.shared_folders_fixture_intents, applied_intents);
            tab_to_access(&mut harness, &state, &reload, false);
            assert_text_visible(&mut harness, &state, "Current access could not be confirmed. Review it again before applying.");
            assert_text_visible(&mut harness, &state, "Cancel to return to shared folders.");
            assert_text_visible(&mut harness, &state, "Access changed. Current permissions could not be confirmed.");
            let recovery_view = harness.inspect(&state);
            assert!(!recovery_view.texts.iter().any(|(value, _)| value.starts_with("Existing access stays in effect")),
                "uncertain recovery must not assure that the old access is still in effect");
            let current_access = recovery_view.texts.iter().find(|(value, _)|
                value == "Access changed. Current permissions could not be confirmed.").unwrap().1;
            let retained_help = recovery_view.texts.iter().find(|(value, _)|
                value == "Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.").unwrap().1;
            assert!(current_access.y + current_access.height <= retained_help.y + 0.5,
                "the actual access uncertainty precedes lower-priority retained-edit help");
            files_render_capture(&mut harness, &state, 1, "shared-folders-access-recovery-light-520x480.rgba");
            activate(&mut harness, &mut state, &reload, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ReloadAccess { review: recovery_id, share: own_key.clone() });
            // The original owner is still getting current policy. A newer observation clears
            // UI pending, but must not admit a second Get while the same recovery is Opening.
            let reloading_intents = state.shared_folders_fixture_intents.clone();
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.phase = sf::ExportPhase::Opening;
                review.cancel_available = true;
            }
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&reload).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap()
                .target(&sf::Control::CancelReview(recovery_id)).is_some());
            let opening = observe_view(&mut harness, &state);
            assert!(opening.controls.iter().any(|entry| entry.0 == id(&state, &reload) && !entry.2));
            assert!(opening.controls.iter().any(|entry| entry.0 == id(&state, &sf::Control::CancelReview(recovery_id)) && entry.2));
            assert_eq!(state.shared_folders_fixture_intents, reloading_intents);
            let fresh_id = OpaqueId::new();
            let fresh_policy = FolderPolicy { version: 1, ceiling: no_access,
                grants: vec![FolderGrant { principal: local_principal, rights: read }] };
            projection.revision += 1;
            if let sf::Screen::Review(review) = &mut projection.screen {
                review.id = fresh_id; review.purpose = sf::ReviewPurpose::ManageAccess {
                    editor: access_editor, preview: None, recovery: false, apply_available: false };
                review.phase = sf::ExportPhase::Ready; review.recipients = access(false, true);
                let choices = review.access.as_mut().unwrap();
                choices.policy = fresh_policy.clone(); choices.preview_available = true; choices.requested_write_retained = false;
            }
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::AccessEnabled(fresh_id), true);
            assert_eq!(draft(&state), fresh_policy, "recovery uses the current exact owner policy, not the prior edited draft");
            assert_access_checkbox(&mut harness, &state, &sf::Control::AccessEnabled(fresh_id), false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&apply).is_none());
            let cancel_manage = sf::Control::CancelReview(fresh_id);
            tab_to_access(&mut harness, &state, &cancel_manage, false);
            let queued_old_cancel = state.shared_folders_fixture.as_ref().unwrap().target(&cancel_manage).unwrap();
            activate(&mut harness, &mut state, &cancel_manage, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CancelAccess {
                review: fresh_id, editor: access_editor, share: own_key.clone() });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &manage, true);
            assert!(matches!(projection.own[0].phase, sf::ExportPhase::Sharing));
            assert_eq!(state.shared_folders_fixture_intents.len(), 18,
                "the original ten operations including reconnect Refresh plus initial Choose/Preview/Cancel and Manage/Preview/Apply/Reload/Cancel");
            assert_eq!(state.shared_folders_fixture_intents.iter().filter(|intent|
                matches!(intent.operation, sf::Operation::ApplyAccess { .. })).count(), 1);
            assert!(!state.shared_folders_fixture_intents.iter().any(|intent|
                matches!(intent.operation, sf::Operation::Start { .. } | sf::Operation::Stop(_))));
            assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.pending_operation.is_none());

            // A new editor for the same export is distinct from the completed original editor.
            activate(&mut harness, &mut state, &manage, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ManageAccess(own_key.clone()));
            let replacement_editor = OpaqueId::new();
            let replacement_review = OpaqueId::new();
            assert_ne!(replacement_editor, access_editor);
            projection.revision += 1;
            let mut replacement_choices = choices.clone();
            replacement_choices.policy = fresh_policy;
            replacement_choices.requested_write_retained = false;
            projection.screen = sf::Screen::Review(sf::Review { additions: None, id: replacement_review, key: own_key.clone(),
                name: "Project photos".into(), local_path: projection.own[0].local_path.clone(),
                recipients: access(false, true), purpose: sf::ReviewPurpose::ManageAccess {
                    editor: replacement_editor, preview: None, recovery: false, apply_available: false },
                access: Some(replacement_choices), phase: sf::ExportPhase::Ready,
                start_available: false, cancel_available: true });
            project(&mut harness, &mut state, projection.clone());
            let replacement_intents = state.shared_folders_fixture_intents.clone();
            reject_review_target(&mut state, queued_old_cancel, &projection, &replacement_intents);
            assert_focus(&mut harness, &state, &sf::Control::AccessEnabled(replacement_review), true);
            let replacement_cancel = sf::Control::CancelReview(replacement_review);
            tab_to_access(&mut harness, &state, &replacement_cancel, false);
            activate(&mut harness, &mut state, &replacement_cancel, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CancelAccess {
                review: replacement_review, editor: replacement_editor, share: own_key.clone() });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &manage, true);
            assert_eq!(state.shared_folders_fixture_intents.len(), 20,
                "the prior eighteen exact operations including reconnect Refresh plus a separate Manage/Cancel editor");
            assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.pending_operation.is_none());

            // New-file permission is a separate explicit choice, never inferred from saved write bits.
            let additions_base_intents = state.shared_folders_fixture_intents.len();
            let additions_key = key("new-file-review", "b");
            let additions_local = FolderPrincipal::Account { account: additions_key.account_id.clone() };
            let additions_policy = FolderPolicy { version: 1,
                ceiling: FolderRights { read: true, write: true },
                grants: vec![FolderGrant { principal: additions_local.clone(),
                    rights: FolderRights { read: true, write: true } }] };
            additions_policy.validate().unwrap();
            let mut last_audience = None;
            for attempt in 0..3 {
                tab_to_additions(&mut harness, &state, &sf::Control::Choose, false);
                activate(&mut harness, &mut state, &sf::Control::Choose, key::Named::Enter);
                assert_intent(&state, &projection, sf::Operation::ChooseFolder);
                let additions_id = OpaqueId::new();
                let additions_choices = sf::AccessChoices { policy: additions_policy.clone(),
                    options: vec![sf::AccessOption { principal: additions_local.clone(),
                        display_name: None, is_local: true, add_available: true }],
                    preview_available: true, requested_write_retained: true };
                projection.revision += 1;
                projection.screen = sf::Screen::Review(sf::Review { id: additions_id,
                    key: additions_key.clone(), name: "Incoming project photos".into(),
                    local_path: "/owned/shared-folder-fixture/incoming-photos".into(),
                    recipients: access(true, false), purpose: sf::ReviewPurpose::StartSharing,
                    access: Some(additions_choices), additions: Some(sf::AdditionsPreparation::Available {
                        policy_revision: 11, prepare_available: true }), phase: sf::ExportPhase::Ready,
                    start_available: true, cancel_available: true });
                project(&mut harness, &mut state, projection.clone());
                assert_focus(&mut harness, &state, &sf::Control::CancelReview(additions_id), false);
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(additions_id)).is_some(),
                    "ordinary read-only Start remains available before additions are chosen");
                let untouched = state.shared_folders_fixture_intents.clone();
                let choose_additions = sf::Control::ChangeAdditions(additions_id);
                tab_to_additions(&mut harness, &state, &choose_additions, true);
                activate(&mut harness, &mut state, &choose_additions, key::Named::Enter);
                let consent = sf::Control::AdditionsConsent(additions_id);
                let read_ceiling = sf::Control::AdditionsReadEnabled(additions_id);
                let prepare = sf::Control::PrepareAdditions(additions_id);
                assert_focus(&mut harness, &state, &consent, true);
                assert_access_checkbox(&mut harness, &state, &consent, false);
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&prepare).is_none(),
                    "saved requested write does not substitute for explicit new-file consent");
                assert_full_text_horizontal(&mut harness, &state,
                    "Select Allow new files only before preparing this folder.");
                assert!(harness.inspect(&state).texts.iter().any(|(value, _)|
                    value == "Prepare allows files up to 64 MiB, with 64 MiB total temporary upload space."),
                    "fresh larger-file consent is disclosed before Prepare");
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(additions_id)).is_none());
                assert_eq!(state.shared_folders_fixture_intents, untouched);
                if attempt == 0 {
                    tab_to_additions(&mut harness, &state, &read_ceiling, true);
                    activate(&mut harness, &mut state, &read_ceiling, key::Named::Space);
                    assert_access_checkbox(&mut harness, &state, &read_ceiling, false);
                    assert_access_checkbox(&mut harness, &state, &consent, false);
                    assert!(state.shared_folders_fixture.as_ref().unwrap().target(&consent).is_none(),
                        "new-file consent cannot silently enable Read");
                    activate(&mut harness, &mut state, &read_ceiling, key::Named::Space);
                    let local_read = sf::Control::AdditionsReadPrincipal(additions_id, additions_local.clone());
                    let local_add = sf::Control::AdditionsPrincipal(additions_id, additions_local.clone());
                    tab_to_additions(&mut harness, &state, &local_read, true);
                    activate(&mut harness, &mut state, &local_read, key::Named::Space);
                    assert_access_checkbox(&mut harness, &state, &local_read, false);
                    assert!(state.shared_folders_fixture.as_ref().unwrap().target(&local_add).is_none());
                    activate(&mut harness, &mut state, &local_read, key::Named::Space);
                    assert_access_checkbox(&mut harness, &state, &local_add, false);
                    tab_to_additions(&mut harness, &state, &local_add, true);
                    activate(&mut harness, &mut state, &local_add, key::Named::Space);
                    assert_access_checkbox(&mut harness, &state, &local_add, true);
                }
                tab_to_additions(&mut harness, &state, &consent, true);
                activate(&mut harness, &mut state, &consent, key::Named::Space);
                assert_access_checkbox(&mut harness, &state, &consent, true);
                assert_access_footer(&mut harness, &state,
                    &[sf::Control::CancelAdditionsEdit(additions_id), prepare.clone()]);
                assert_eq!(state.shared_folders_fixture_intents, untouched,
                    "all local read/additions choices leave owner effects unchanged");
                if attempt == 0 {
                    assert_text_visible(&mut harness, &state, "Allow new files only");
                    assert_full_text_horizontal(&mut harness, &state,
                        "New files only. Existing files cannot be replaced, changed or deleted.");
                    let additions_probe = harness.inspect(&state);
                    let additions_view = observe_view(&mut harness, &state);
                    let heading = |label: &str| additions_probe.texts.iter()
                        .find(|(value, _)| value == label).unwrap().1;
                    let control_bounds = |control: &sf::Control| additions_view.controls.iter()
                        .find(|entry| entry.0 == id(&state, control)).unwrap().5;
                    let folder_heading = heading("Folder permissions");
                    let audience_heading = heading("Accounts and groups");
                    let audience_help = heading("Choose who may use the permissions above.");
                    let read_bounds = control_bounds(&read_ceiling);
                    let consent_bounds = control_bounds(&consent);
                    let principal_read = control_bounds(&sf::Control::AdditionsReadPrincipal(additions_id, additions_local.clone()));
                    let principal_add = control_bounds(&sf::Control::AdditionsPrincipal(additions_id, additions_local.clone()));
                    assert!(folder_heading.y + folder_heading.height <= read_bounds.y + 0.5
                        && read_bounds.y + read_bounds.height <= consent_bounds.y + 0.5
                        && consent_bounds.y + consent_bounds.height <= audience_heading.y + 0.5
                        && audience_heading.y + audience_heading.height <= principal_read.y + 0.5
                        && audience_help.y + audience_help.height <= principal_read.y + 0.5
                        && principal_read.y + principal_read.height <= principal_add.y + 0.5,
                        "the two folder-wide permissions precede the distinct named read/addition rules");
                    assert_full_text_horizontal(&mut harness, &state, "Folder permissions");
                    assert_full_text_horizontal(&mut harness, &state, "Accounts and groups");
                    assert_text_visible(&mut harness, &state, "Any selected rule may allow access.");
                    assert_full_text_horizontal(&mut harness, &state, "Any selected rule may allow access.");
                    assert_full_text_horizontal(&mut harness, &state,
                        "Prepare checks access and may create temporary files. Cancel then waits for cleanup.");
                    files_render_capture(&mut harness, &state, 1,
                        "shared-folders-additions-selection-light-520x480.rgba");
                }
                let queued_prepare = state.shared_folders_fixture.as_ref().unwrap().target(&prepare).unwrap();
                tab_to_additions(&mut harness, &state, &prepare, false);
                activate(&mut harness, &mut state, &prepare, key::Named::Enter);
                assert_intent(&state, &projection, sf::Operation::PrepareAdditions {
                    review: additions_id, share: additions_key.clone(), policy: additions_policy.clone() });
                let cancel = sf::Control::CancelReview(additions_id);
                assert_focus(&mut harness, &state, &cancel, false);
                assert_access_footer(&mut harness, &state, std::slice::from_ref(&cancel));
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&prepare).is_none());
                assert!(state.shared_folders_fixture.as_ref().unwrap()
                    .target(&sf::Control::CancelAdditionsEdit(additions_id)).is_none());
                let preparing_intents = state.shared_folders_fixture_intents.clone();
                reject_review_target(&mut state, queued_prepare, &projection, &preparing_intents);
                // An actual in-flight owner observation clears generic UI pending, but only
                // the original Cancel may remain actionable while preparation is running.
                projection.revision += 1;
                if let sf::Screen::Review(review) = &mut projection.screen {
                    review.phase = sf::ExportPhase::Opening;
                    review.start_available = false;
                    review.additions = Some(sf::AdditionsPreparation::Preparing { policy_revision: 11 });
                }
                project(&mut harness, &mut state, projection.clone());
                assert_focus(&mut harness, &state, &cancel, false);
                assert_access_footer(&mut harness, &state, std::slice::from_ref(&cancel));
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&prepare).is_none());
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::ChangeAccess(additions_id)).is_none());
                if attempt == 0 {
                    activate(&mut harness, &mut state, &cancel, key::Named::Enter);
                    assert_intent(&state, &projection, sf::Operation::CancelReview {
                        review: additions_id, share: additions_key.clone() });
                } else {
                    let confirmation = OpaqueId::new();
                    let mut audience = additions_audience(&additions_key, &additions_policy);
                    audience.limits.max_file_bytes = 64 * 1024 * 1024;
                    audience.limits.max_receiving_bytes = 64 * 1024 * 1024;
                    assert!(audience.policy.audience.iter().all(|account| !account.effective.write)
                        && audience.accounts.iter().any(|account| account.can_add_new_files),
                        "typed additions access is separate from read protocol effective write");
                    projection.revision += 1;
                    if let sf::Screen::Review(review) = &mut projection.screen {
                        review.phase = sf::ExportPhase::Ready;
                        review.additions = Some(sf::AdditionsPreparation::Prepared { confirmation,
                            policy: additions_policy.clone(), audience: Box::new(audience.clone()), start_available: true });
                    }
                    project(&mut harness, &mut state, projection.clone());
                    assert_focus(&mut harness, &state, &cancel, false);
                    let start = sf::Control::StartAdditions(additions_id, confirmation);
                    assert_access_footer(&mut harness, &state, &[cancel.clone(), start.clone()]);
                    assert!(state.shared_folders_fixture.as_ref().unwrap()
                        .target(&sf::Control::StartAdditions(additions_id, OpaqueId::new())).is_none(),
                        "a current review cannot substitute a different prepared confirmation");
                    assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Start(additions_id)).is_none());
                    assert_text_visible(&mut harness, &state, "Permissions after Start sharing");
                    for text in ["New-file permissions", "You · Can add new files",
                        "Read access", "You · Can read files",
                        "Existing names are preserved. Files cannot be overwritten, edited or deleted.",
                        "Each device will still need resource permission and the selected folder rules.",
                        "File limit: 64.0 MiB · Receiving limit: 64.0 MiB"] {
                        assert_text_visible(&mut harness, &state, text);
                    }
                    assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                        value == "Access" || value == "You · Read-only"
                            || value == "These additions apply only after Start sharing."
                            || value == "Read access applies only after Start sharing."
                            || value == "You · Can add new files after Start sharing"
                            || value == "New files only · Existing files cannot be edited or deleted"
                            || value.starts_with("These are current account results.")
                            || value.contains("8388608 bytes") || value.contains("33554432 bytes")),
                        "prepared additions distinguish future new-file permission from read access and use human-readable limits");
                    assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value ==
                        "Read-only · This share cannot accept edits"), "the whole folder is not mislabeled read-only");
                    let grouped = harness.inspect(&state);
                    for label in ["Permissions after Start sharing",
                        "Existing names are preserved. Files cannot be overwritten, edited or deleted."] {
                        assert_eq!(grouped.texts.iter().filter(|(text, _)| text == label).count(), 1,
                            "one scoped prospective heading and one no-overwrite restriction");
                    }
                    let heading = grouped.texts.iter().find(|(text, _)| text == "Permissions after Start sharing").unwrap().1;
                    for label in ["You · Can add new files", "You · Can read files"] {
                        let rights = grouped.texts.iter().find(|(text, _)| text == label).unwrap().1;
                        assert!(heading.y + heading.height <= rights.y,
                            "named permissions remain inside the prospective group below its heading");
                    }
                    let queued_start = state.shared_folders_fixture.as_ref().unwrap().target(&start).unwrap();
                    if attempt == 1 {
                        files_render_capture(&mut harness, &state, 1,
                            "shared-folders-additions-confirmation-light-520x480.rgba");
                        let details = sf::Control::ReviewDetails(additions_id, additions_key.clone());
                        tab_to_additions(&mut harness, &state, &details, true);
                        activate(&mut harness, &mut state, &details, key::Named::Enter);
                        assert_focus(&mut harness, &state, &details, true);
                        assert_full_text_horizontal(&mut harness, &state, &format!(
                            "Additions account: {} · Device: {}", additions_key.account_id, additions_key.device_id));
                        assert_full_text_horizontal(&mut harness, &state, &format!(
                            "Additions resource: {} / {}", additions_key.resource.app_id, additions_key.resource.resource_id));
                        assert_full_text_horizontal(&mut harness, &state, &format!(
                            "Account ID: {} · New-file permission after Start sharing: true", additions_key.account_id));
                        activate(&mut harness, &mut state, &details, key::Named::Space);
                        let change = sf::Control::ChangeAccess(additions_id);
                        tab_to_additions(&mut harness, &state, &change, true);
                        activate(&mut harness, &mut state, &change, key::Named::Enter);
                        assert_focus(&mut harness, &state, &sf::Control::AccessEnabled(additions_id), true);
                        let edit_cancel = sf::Control::CancelAccessEdit(additions_id);
                        tab_to_additions(&mut harness, &state, &edit_cancel, false);
                        activate(&mut harness, &mut state, &edit_cancel, key::Named::Enter);
                        assert!(state.shared_folders_fixture.as_ref().unwrap().target(&start).is_none(),
                            "entering any policy edit invalidates preparation, including Cancel edit");
                        assert_full_text_horizontal(&mut harness, &state,
                            "Preparation no longer applies. Cancel and select this folder again before allowing new files.");
                        reject_review_target(&mut state, queued_start, &projection, &preparing_intents);
                        tab_to_additions(&mut harness, &state, &cancel, false);
                        activate(&mut harness, &mut state, &cancel, key::Named::Enter);
                        assert_intent(&state, &projection, sf::Operation::CancelReview {
                            review: additions_id, share: additions_key.clone() });
                    } else {
                        projection.revision += 1;
                        if let sf::Screen::Review(review) = &mut projection.screen
                            && let Some(sf::AdditionsPreparation::Prepared { audience, .. }) = &mut review.additions {
                            audience.armed = true;
                        }
                        project(&mut harness, &mut state, projection.clone());
                        assert!(state.shared_folders_fixture.as_ref().unwrap().target(&start).is_none(),
                            "an already armed audience cannot admit a second prepared Start");
                        // A newer unconfirmed audience cannot inherit a previously queued Start.
                        projection.revision += 1;
                        if let sf::Screen::Review(review) = &mut projection.screen
                            && let Some(sf::AdditionsPreparation::Prepared { audience, .. }) = &mut review.additions {
                            audience.current = false; audience.armed = false;
                        }
                        project(&mut harness, &mut state, projection.clone());
                        assert!(state.shared_folders_fixture.as_ref().unwrap().target(&start).is_none());
                        assert!(harness.inspect(&state).texts.iter().any(|(value, _)|
                            value == "Current additions permissions could not be confirmed."));
                        assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                            value.starts_with("You · Can add new files") || value.starts_with("These are current account results.")),
                            "an unconfirmed prepared audience cannot retain positive additions authority text");
                        reject_review_target(&mut state, queued_start, &projection, &preparing_intents);
                        projection.revision += 1;
                        if let sf::Screen::Review(review) = &mut projection.screen
                            && let Some(sf::AdditionsPreparation::Prepared { audience, .. }) = &mut review.additions {
                            audience.current = true;
                        }
                        project(&mut harness, &mut state, projection.clone());
                        tab_to_additions(&mut harness, &state, &start, false);
                        activate(&mut harness, &mut state, &start, key::Named::Enter);
                        assert_intent(&state, &projection, sf::Operation::StartAdditions {
                            review: additions_id, share: additions_key.clone(), confirmation });
                        // Match the controller's failed Start projection: the prepared audience is
                        // unavailable, so neither the heading nor a disabled action may imply rollback.
                        let failed_start_intents = state.shared_folders_fixture_intents.clone();
                        projection.revision += 1;
                        if let sf::Screen::Review(review) = &mut projection.screen {
                            review.phase = sf::ExportPhase::Failed(sf::Issue::Unavailable);
                            review.recipients = sf::AccessSummary::Unavailable(sf::Issue::Unavailable);
                            review.start_available = false;
                            review.additions = Some(sf::AdditionsPreparation::Unavailable(sf::Issue::Unavailable));
                        }
                        project(&mut harness, &mut state, projection.clone());
                        harness.apply(&state, iced::advanced::widget::operate(
                            iced::advanced::widget::operation::scrollable::scroll_to(
                                state.shared_folders_fixture.as_ref().unwrap().body_id(),
                                scrollable::AbsoluteOffset { x: Some(0.0), y: Some(0.0) },
                            ),
                        ));
                        assert_text_visible(&mut harness, &state, "New-file access could not be confirmed");
                        assert_full_text_horizontal(&mut harness, &state, "New-file access could not be confirmed");
                        assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                            value == "Read-only · This share cannot accept edits"
                                || value.starts_with("You · Can add new files")),
                            "a failed Start observation proves neither read-only rollback nor current new-file permission");
                        let failed_view = observe_view(&mut harness, &state);
                        let disabled_start = failed_view.controls.iter().find(|entry|
                            entry.0 == id(&state, &sf::Control::Start(additions_id))).unwrap();
                        assert_eq!(disabled_start.1, "Start sharing Incoming project photos");
                        assert!(!disabled_start.2 && state.shared_folders_fixture.as_ref().unwrap()
                            .target(&sf::Control::Start(additions_id)).is_none());
                        assert!(state.shared_folders_fixture.as_ref().unwrap().target(&start).is_none());
                        assert_access_footer(&mut harness, &state, std::slice::from_ref(&cancel));
                        tab_to_additions(&mut harness, &state, &cancel, false);
                        assert_eq!(state.shared_folders_fixture_intents, failed_start_intents);
                        files_render_capture(&mut harness, &state, 1,
                            "shared-folders-additions-start-unconfirmed-light-520x480.rgba");
                        // The following active/Stop cases are separate owner-projected widget
                        // observations, not evidence that this failure rolled back or recovered.
                        last_audience = Some(audience);
                    }
                }
                projection.revision += 1;
                projection.screen = sf::Screen::Overview;
                if attempt == 2 {
                    let mut armed = last_audience.clone().unwrap(); armed.prospective = false; armed.armed = true;
                    projection.own = vec![sf::OwnShare { key: additions_key.clone(), name: "Incoming project photos".into(),
                        local_path: "/owned/shared-folder-fixture/incoming-photos".into(), recipients: access(false, false),
                        phase: sf::ExportPhase::Sharing, cleanup_pending: false, io_joined: false,
                        provider_outputs_settled: true, notification_pending: false, announcement_incomplete: false,
                        stop_available: true, manage_access_available: true,
                        additions: Some(armed), upload_cleanup: None }];
                    projection.available.clear();
                }
                project(&mut harness, &mut state, projection.clone());
                assert_focus(&mut harness, &state, &if attempt == 2 { sf::Control::Details(additions_key.clone()) }
                    else { sf::Control::Choose }, attempt == 2);
                if attempt == 2 {
                    let active = harness.inspect(&state);
                    for expected in ["New-file additions are active for this folder.", "You · Can add new files",
                        "Read access", "You · Can read files"] {
                        assert!(active.texts.iter().any(|(value, _)| value == expected),
                            "actual active additions retain their current permission wording: {expected}");
                    }
                    assert!(!active.texts.iter().any(|(value, _)| value.starts_with("Last reviewed")
                        || value.contains("after Start sharing")), "active additions are not presented as retained or prospective");
                }
            }
            assert_eq!(state.shared_folders_fixture_intents.len(), additions_base_intents + 9,
                "three exact Choose/Prepare/Cancel-or-Start sequences; local choices emit nothing");
            let stop_additions = sf::Control::Stop(additions_key.clone());
            tab_to_additions(&mut harness, &state, &stop_additions, true);
            activate(&mut harness, &mut state, &stop_additions, key::Named::Enter);
            assert_focus(&mut harness, &state, &sf::Control::CancelStop(additions_key.clone()), false);
            let confirm_stop = sf::Control::ConfirmStop(additions_key.clone());
            tab_to_additions(&mut harness, &state, &confirm_stop, false);
            activate(&mut harness, &mut state, &confirm_stop, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::Stop(additions_key.clone()));
            projection.revision += 1;
            let owned = &mut projection.own[0];
            owned.phase = sf::ExportPhase::Stopped; owned.stop_available = false;
            owned.manage_access_available = false; owned.io_joined = true; owned.provider_outputs_settled = true;
            owned.additions.as_mut().unwrap().armed = false;
            owned.upload_cleanup = Some(sf::UploadCleanup { storage_entered: true, staging_retired: false,
                recovery_locator: Some("/owned/shared-folder-fixture/original-staging".into()),
                retained_receipts: 0, cleanup_pending: false, retained_recovery: false });
            state.theme_mode = ThemeMode::Dark;
            project(&mut harness, &mut state, projection.clone());
            let details = sf::Control::Details(additions_key.clone());
            // Select the ordinary current card action, then inspect its visible preceding cleanup status.
            focus(&mut harness, &state, &sf::Control::Refresh);
            tab_to_additions(&mut harness, &state, &details, true);
            for expected in ["Last reviewed read access", "You · Read allowed in last review",
                "Last reviewed new-file permissions", "New-file additions are inactive.", "You · Allowed in last review",
                "Last reviewed settings, not current permission to add files.",
                "File limit: 64.0 MiB · Receiving limit: 64.0 MiB"] {
                assert_text_visible(&mut harness, &state, expected);
            }
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                value == "You · Can add new files" || value == "You · Can read files"
                    || value == "You · Read-only" || value.starts_with("These are current account results.")
                    || value == "New-file additions are active for this folder."),
                "stopped cleanup labels retained results as history even when the retained audience current bit is true");
            assert_text_visible(&mut harness, &state, "Finishing new-file cleanup. Keep Centeral open.");
            assert_full_text_horizontal(&mut harness, &state, "Cleanup pending");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "New-file cleanup complete."),
                "zero retained receipts cannot prove that entered storage was retired");
            projection.revision += 1;
            projection.own[0].upload_cleanup.as_mut().unwrap().cleanup_pending = true;
            projection.own[0].stop_available = true;
            project(&mut harness, &mut state, projection.clone());
            let cleanup_action = observe_view(&mut harness, &state);
            assert!(cleanup_action.controls.iter().any(|entry| entry.0 == id(&state, &stop_additions)
                && entry.1.starts_with("Finish cleanup for Incoming project photos") && entry.2),
                "actual retained cleanup uses the same original Stop target, never an acknowledgment control");
            files_render_capture(&mut harness, &state, 1,
                "shared-folders-additions-cleanup-dark-520x480.rgba");
            // The actual cleanup publisher may discard an unconfirmed additions audience.
            // Its absence cannot turn outstanding cleanup into an affirmative read-only claim.
            let retained_cleanup_share = projection.own[0].clone();
            let cleanup_intents = state.shared_folders_fixture_intents.clone();
            projection.revision += 1;
            projection.own[0].additions = None;
            projection.own[0].recipients = sf::AccessSummary::Unavailable(sf::Issue::Changed);
            projection.own[0].cleanup_pending = true;
            project(&mut harness, &mut state, projection.clone());
            harness.apply(&state, iced::advanced::widget::operate(
                iced::advanced::widget::operation::scrollable::scroll_to(
                    state.shared_folders_fixture.as_ref().unwrap().body_id(),
                    scrollable::AbsoluteOffset { x: Some(0.0), y: Some(0.0) },
                ),
            ));
            assert_text_visible(&mut harness, &state, "Folder sharing · This device");
            assert_full_text_horizontal(&mut harness, &state, "Folder sharing · This device");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Read-only · This device"));
            let unconfirmed_cleanup = observe_view(&mut harness, &state);
            assert!(unconfirmed_cleanup.groups.iter().any(|entry|
                entry.0 == "Incoming project photos. Folder sharing."));
            assert!(!unconfirmed_cleanup.groups.iter().any(|entry|
                entry.0 == "Incoming project photos. Read-only."));
            assert!(unconfirmed_cleanup.controls.iter().any(|entry| entry.0 == id(&state, &stop_additions)
                && entry.1.starts_with("Finish cleanup for Incoming project photos") && entry.2));
            assert_eq!(state.shared_folders_fixture_intents, cleanup_intents);
            files_render_capture(&mut harness, &state, 1,
                "shared-folders-additions-unconfirmed-cleanup-dark-520x480.rgba");
            // At the minimum Files window width, a long real cleanup caption must
            // wrap the decision row, not push an action outside the fixed footer.
            {
                harness.render_view = super::view;
                projection.own[0] = retained_cleanup_share.clone();
                projection.own[0].name = "W".repeat(52);
                projection.revision += 1;
                project(&mut harness, &mut state, projection.clone());
                focus(&mut harness, &state, &stop_additions);
                activate(&mut harness, &mut state, &stop_additions, key::Named::Enter);
                let cancel = sf::Control::CancelStop(additions_key.clone());
                assert_focus(&mut harness, &state, &cancel, false);
                assert_access_footer(&mut harness, &state, &[cancel.clone(), confirm_stop.clone()]);
                let layout = observe_view(&mut harness, &state);
                let cancel_row = layout.controls.iter().find(|c| c.0 == id(&state, &cancel)).unwrap();
                let finish = layout.controls.iter().find(|c| c.0 == id(&state, &confirm_stop)).unwrap();
                assert!(matches!(cancel_row.7, iced_winit::accessibility::ControlRole::Button)
                    && matches!(finish.7, iced_winit::accessibility::ControlRole::Button));
                assert_eq!(cancel_row.1, "Not now");
                assert_eq!(finish.1, format!("Finish cleanup for {}. Local folder: {}",
                    projection.own[0].name, projection.own[0].local_path));
                assert!(cancel_row.5.y + cancel_row.5.height < finish.5.y,
                    "both fully visible actions occupy separate rows");
                let point = finish.5.center();
                let pointer = |h: &mut Harness, s: &State, event: mouse::Event| {
                    h.with_ui(s, |ui, renderer| {
                        let mut messages = Vec::new();
                        let (_, status) = ui.update(&[iced::Event::Mouse(event)], mouse::Cursor::Available(point),
                            renderer, &mut iced::advanced::clipboard::Null, &mut messages);
                        assert!(messages.is_empty(), "no activation on press or stale release");
                        status
                    })
                };
                let queued = state.shared_folders_fixture.as_ref().unwrap().target(&confirm_stop).unwrap();
                assert_eq!(pointer(&mut harness, &state, mouse::Event::ButtonPressed(mouse::Button::Left)),
                    [iced::event::Status::Captured]);
                assert_focus(&mut harness, &state, &confirm_stop, false);
                projection.own[0].stop_available = false;
                projection.revision += 1;
                project(&mut harness, &mut state, projection.clone());
                let revoked = observe_view(&mut harness, &state);
                assert!(!revoked.controls.iter().find(|c| c.0 == id(&state, &confirm_stop)).unwrap().2);
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&confirm_stop).is_none());

                projection.own[0].stop_available = true;
                projection.revision += 1;
                project(&mut harness, &mut state, projection.clone());
                let restored = observe_view(&mut harness, &state);
                let fresh = restored.controls.iter().find(|c| c.0 == id(&state, &confirm_stop)).unwrap();
                assert!(fresh.2 && fresh.5.contains(point));
                let _ = pointer(&mut harness, &state, mouse::Event::ButtonReleased(mouse::Button::Left));
                reject_files_target(&mut state, queued, &projection, &cleanup_intents);
                focus(&mut harness, &state, &cancel);
                activate(&mut harness, &mut state, &cancel, key::Named::Space);
                assert_focus(&mut harness, &state, &stop_additions, true);
                assert_eq!(state.shared_folders_fixture_intents, cleanup_intents);
                harness.render_view = render;
            }
            projection.revision += 1;
            projection.own[0] = retained_cleanup_share;
            project(&mut harness, &mut state, projection.clone());
            tab_to_additions(&mut harness, &state, &stop_additions, true);
            activate(&mut harness, &mut state, &stop_additions, key::Named::Enter);
            assert_focus(&mut harness, &state, &sf::Control::CancelStop(additions_key.clone()), false);
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value == "Not now"));
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Keep sharing"),
                "cancelling cleanup retry does not promise that a stopped share is still active");
            tab_to_additions(&mut harness, &state, &confirm_stop, false);
            activate(&mut harness, &mut state, &confirm_stop, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::Stop(additions_key.clone()));
            projection.revision += 1;
            projection.own[0].upload_cleanup.as_mut().unwrap().staging_retired = true;
            projection.own[0].upload_cleanup.as_mut().unwrap().cleanup_pending = false;
            projection.own[0].stop_available = false;
            project(&mut harness, &mut state, projection.clone());
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value == "New-file cleanup complete."));
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value == "You · Allowed in last review"));
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "You · Can add new files"),
                "completed cleanup does not reactivate last-reviewed permissions");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Cleanup pending"));
            // A distinct owner-projected cold record preserves unresolved debt without
            // claiming a live operation must keep the application open.
            projection.revision += 1;
            let recovery = projection.own[0].upload_cleanup.as_mut().unwrap();
            recovery.staging_retired = false;
            recovery.cleanup_pending = true;
            recovery.retained_recovery = true;
            project(&mut harness, &mut state, projection.clone());
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value == "Cleanup pending"));
            assert_full_text_horizontal(&mut harness, &state,
                "Cleanup recovery is saved. Centeral can close normally.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                value == "Finishing new-file cleanup. Keep Centeral open." || value == "New-file cleanup complete."),
                "retained recovery is neither a live wait nor a completed cleanup claim");
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&stop_additions).is_none(),
                "cold recovery wording is explicit and does not rely on Stop availability");
            assert_eq!(state.shared_folders_fixture_intents.len(), additions_base_intents + 11,
                "receipt consumption is owner work, with no invented human acknowledgment action");
            assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.pending_operation.is_none());
            // Outbound additions are a distinct owner-projected flow, mounted under the
            // actual Files header. These snapshots do not open a session or source file.
            fn upload_mut(projection: &mut sf::Projection) -> &mut sf::AddFile {
                let sf::Screen::AddFile(upload) = &mut projection.screen else { panic!("upload projection"); };
                upload
            }
            fn fixed_upload_text(harness: &mut Harness, state: &State, expected: &str) {
                let probe = harness.inspect(state);
                let bounds = probe.texts.iter().find(|(value, _)| value == expected).unwrap().1;
                let body = observe_view(harness, state).scrolls[0].0;
                unified_visible(bounds, Rectangle::with_size(harness.size), expected);
                assert!(bounds.y >= body.y + body.height - 0.5,
                    "upload feedback and decisions stay outside the scroll body: {expected}");
            }
            fn reject_files_target(state: &mut State, target: sf::SemanticTarget,
                projection: &sf::Projection, intents: &[sf::Intent]) {
                assert!(semantics::Target::SharedFolders(target.clone()).resolve(state).is_none());
                assert_eq!(update(state, Message::SharedFolders(shared_folders_app::Message::Ui(
                    Box::new(sf::Message::Activate(target))))).units(), 0);
                assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), projection);
                assert_eq!(state.shared_folders_fixture_intents.as_slice(), intents);
            }
            let upload_intents = state.shared_folders_fixture_intents.len();
            state.theme_mode = ThemeMode::Light;
            state.files_pane = FilesPane::SharedFolders;
            harness.render_view = super::view;
            harness.size = Size::new(520.0, 480.0);
            harness.dispatch(&mut state, Message::Resized(520.0));
            projection.revision += 1;
            projection.screen = sf::Screen::Overview;
            projection.own.clear();
            projection.addition_recovery.clear();
            projection.available = vec![sf::AvailableShare { key: available_key.clone(),
                name: "Reference documents".into(), device_name: "Studio laptop".into(),
                issue: None, browse_available: true }];
            project(&mut harness, &mut state, projection.clone());
            let check = sf::Control::CheckAdditions(available_key.clone());
            focus(&mut harness, &state, &sf::Control::Refresh);
            tab_to_additions(&mut harness, &state, &check, true);
            activate(&mut harness, &mut state, &check, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CheckAdditions(available_key.clone()));
            let upload_id = OpaqueId::new();
            let mut upload = sf::AddFile {
                id: upload_id, key: available_key.clone(), name: "Reference documents".into(),
                device_name: "Studio laptop".into(), directory: None, source: None,
                confirmation: None, max_file_bytes: 0, phase: sf::AddFilePhase::Checking,
                choose_available: false, add_available: false, get_available: false,
                cancel_available: true, close_available: false, cleanup_pending: true,
            };
            projection.revision += 1;
            projection.screen = sf::Screen::AddFile(upload.clone());
            project(&mut harness, &mut state, projection.clone());
            let cancel_upload = sf::Control::CancelUpload(upload_id);
            let choose_upload = sf::Control::ChooseUpload(upload_id);
            assert_focus(&mut harness, &state, &cancel_upload, false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&choose_upload).is_none());
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)|
                value == "Choose source file..." || value.starts_with("Added ·")),
                "catalog discovery is not fresh upload authority or a committed receipt");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."),
                "outstanding Checking ownership is not a cleanup phase");
            upload.directory = Some("upload-session-root-01".into());
            upload.max_file_bytes = 16 * 1024 * 1024;
            upload.phase = sf::AddFilePhase::Ready;
            upload.choose_available = true;
            projection.revision += 1;
            projection.screen = sf::Screen::AddFile(upload.clone());
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &cancel_upload, false);
            tab_to_additions(&mut harness, &state, &choose_upload, false);
            let retained_cancel_id = id(&state, &cancel_upload);
            activate(&mut harness, &mut state, &choose_upload, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ChooseUpload { upload: upload_id, share: available_key.clone() });
            assert_focus(&mut harness, &state, &cancel_upload, false);
            assert!(harness.inspect(&state).texts.iter().any(|(value, _)| value == "Working..."));
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&choose_upload).is_none());
            for phase in [sf::AddFilePhase::Choosing, sf::AddFilePhase::Capturing] {
                projection.revision += 1;
                let current = upload_mut(&mut projection);
                current.phase = phase; current.choose_available = false;
                project(&mut harness, &mut state, projection.clone());
                assert_eq!(id(&state, &cancel_upload), retained_cancel_id,
                    "same-upload observations retain the original Cancel identity");
                assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Working..."),
                    "the generic pending notice clears without removing the focused footer subtree");
                assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."),
                    "normal chooser/source capture ownership is not a cleanup phase");
                assert_focus(&mut harness, &state, &cancel_upload, false);
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&choose_upload).is_none());
            }
            let source = sf::AddFileSource { name: "draft-notes.txt".into(),
                display_path: "/owned/shared-folder-fixture/source/draft-notes.txt".into(),
                size: 2048, sha256: "7".repeat(64) };
            let confirmation = OpaqueId::new();
            upload.source = Some(source.clone()); upload.confirmation = Some(confirmation);
            upload.choose_available = false; upload.add_available = true;
            projection.revision += 1;
            projection.screen = sf::Screen::AddFile(upload.clone());
            project(&mut harness, &mut state, projection.clone());
            let add = sf::Control::AddFile(upload_id, confirmation);
            assert_focus(&mut harness, &state, &cancel_upload, false);
            for value in ["To: Reference documents on Studio laptop", "Destination: shared-folder root",
                "File: draft-notes.txt", "Captured size: 2.0 KiB"] {
                assert_text_visible(&mut harness, &state, value);
            }
            assert!(observe_view(&mut harness, &state).scrolls[0].2.y.abs() <= 0.5,
                "the initial captured-source confirmation needs no manual reveal");
            assert_full_text_horizontal(&mut harness, &state, "Maximum file size: 16.0 MiB");
            fixed_upload_text(&mut harness, &state, "New file only. An existing name is never replaced.");
            assert_access_footer(&mut harness, &state, &[cancel_upload.clone(), add.clone()]);
            let collapsed = harness.inspect(&state);
            assert!(!collapsed.texts.iter().any(|(value, _)| value.contains(&source.sha256)
                || value.contains(&source.display_path) || value.contains(&available_key.public_key)));
            files_render_capture(&mut harness, &state, 1, "shared-folders-upload-confirmation-light-520x480.rgba");
            let details = sf::Control::UploadDetails(upload_id, available_key.clone());
            let before_details = state.shared_folders_fixture_intents.clone();
            tab_to_additions(&mut harness, &state, &details, true);
            let details_id = id(&state, &details);
            activate(&mut harness, &mut state, &details, key::Named::Enter);
            assert_focus(&mut harness, &state, &details, true);
            assert_eq!(id(&state, &details), details_id);
            assert_full_text_horizontal(&mut harness, &state, &format!("Source: {}", source.display_path));
            assert_full_text_horizontal(&mut harness, &state, "Exact captured size: 2048 bytes");
            assert_full_text_horizontal(&mut harness, &state, &format!("SHA-256: {}", source.sha256));
            let identity = harness.inspect(&state).texts.into_iter().find(|(value, _)|
                value.contains(&available_key.account_id) && value.contains(&available_key.public_key)
                    && value.contains(&available_key.device_id)).expect("expanded exact upload identity").0;
            assert_full_text_horizontal(&mut harness, &state, &identity);
            assert!(observe_view(&mut harness, &state).controls.iter().any(|row|
                row.0 == details_id && row.4 == Some(true)));
            activate(&mut harness, &mut state, &details, key::Named::Space);
            assert_focus(&mut harness, &state, &details, true);
            assert_eq!(state.shared_folders_fixture_intents, before_details);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(
                &sf::Control::AddFile(upload_id, OpaqueId::new())).is_none());
            // A queued decision cannot survive changed parent, captured bytes,
            // confirmation, or exact share identity even with the same upload ID.
            for changed in 0..5 {
                let queued = state.shared_folders_fixture.as_ref().unwrap().target(&add).unwrap();
                let before = state.shared_folders_fixture_intents.clone();
                projection.revision += 1;
                let current = upload_mut(&mut projection);
                match changed {
                    0 => current.directory = Some("different-upload-session-parent".into()),
                    1 => current.source.as_mut().unwrap().sha256 = "8".repeat(64),
                    2 => current.confirmation = Some(OpaqueId::new()),
                    3 => current.key.revision += 1,
                    _ => current.max_file_bytes = source.size - 1,
                }
                project(&mut harness, &mut state, projection.clone());
                reject_files_target(&mut state, queued, &projection, &before);
                if changed == 4 {
                    assert!(state.shared_folders_fixture.as_ref().unwrap().target(&add).is_none(),
                        "captured source cannot exceed the fresh capability limit");
                }
                projection.revision += 1;
                projection.screen = sf::Screen::AddFile(upload.clone());
                project(&mut harness, &mut state, projection.clone());
            }
            let before_foreign = projection.clone();
            let mut foreign = projection.clone();
            foreign.scope.controller = OpaqueId::new(); foreign.revision += 1;
            project(&mut harness, &mut state, foreign);
            assert_eq!(state.shared_folders_fixture.as_ref().unwrap().projection(), &before_foreign);
            tab_to_additions(&mut harness, &state, &add, false);
            activate(&mut harness, &mut state, &add, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::AddFile {
                upload: upload_id, share: available_key.clone(), confirmation });
            assert_focus(&mut harness, &state, &cancel_upload, false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&add).is_none());
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.phase = sf::AddFilePhase::Sending { bytes: 17, total: source.size };
            current.add_available = false;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &cancel_upload, false);
            fixed_upload_text(&mut harness, &state, "draft-notes.txt");
            fixed_upload_text(&mut harness, &state, "Sending: 17 B of 2.0 KiB");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."),
                "active sending is not mislabeled as cleanup despite retained ownership");
            assert_access_footer(&mut harness, &state, std::slice::from_ref(&cancel_upload));
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value.starts_with("Added ·")));
            files_render_capture(&mut harness, &state, 1, "shared-folders-upload-progress-light-520x480.rgba");
            projection.revision += 1;
            upload_mut(&mut projection).phase = sf::AddFilePhase::Verifying;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &cancel_upload, false);
            fixed_upload_text(&mut harness, &state, "Checking the result...");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."));
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value.starts_with("Added ·")));
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.phase = sf::AddFilePhase::RecoveryRequired;
            current.get_available = true; current.close_available = true; current.cleanup_pending = true;
            state.theme_mode = ThemeMode::Dark;
            project(&mut harness, &mut state, projection.clone());
            let get = sf::Control::GetUpload(upload_id);
            tab_to_additions(&mut harness, &state, &get, false);
            fixed_upload_text(&mut harness, &state, "The result is not confirmed.");
            fixed_upload_text(&mut harness, &state, "Cleanup pending.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."),
                "retained recovery awaiting Check result is not active cleanup");
            assert_access_footer(&mut harness, &state,
                &[cancel_upload.clone(), get.clone(), sf::Control::CloseUpload(upload_id)]);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&add).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::CloseUpload(upload_id)).is_some());
            files_render_capture(&mut harness, &state, 1, "shared-folders-upload-recovery-dark-520x480.rgba");
            activate(&mut harness, &mut state, &get, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::GetUpload { upload: upload_id, share: available_key.clone() });
            assert_focus(&mut harness, &state, &cancel_upload, false);
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.phase = sf::AddFilePhase::Added { bytes: source.size };
            current.get_available = false; current.cancel_available = false;
            current.close_available = true; current.cleanup_pending = false;
            project(&mut harness, &mut state, projection.clone());
            fixed_upload_text(&mut harness, &state, "Added · 2.0 KiB");
            let close = sf::Control::CloseUpload(upload_id);
            tab_to_additions(&mut harness, &state, &close, false);
            activate(&mut harness, &mut state, &close, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CloseUpload { upload: upload_id, share: available_key.clone() });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &check, true);
            // Cancellation admitted during source selection follows the original
            // upload, even if an already-queued Ready observation arrives later.
            activate(&mut harness, &mut state, &check, key::Named::Enter);
            let cancelled_id = OpaqueId::new();
            let mut cancelled = upload.clone();
            cancelled.id = cancelled_id; cancelled.source = None; cancelled.confirmation = None;
            cancelled.choose_available = true; cancelled.add_available = false;
            projection.revision += 1; projection.screen = sf::Screen::AddFile(cancelled.clone());
            project(&mut harness, &mut state, projection.clone());
            let cancel = sf::Control::CancelUpload(cancelled_id);
            let choose = sf::Control::ChooseUpload(cancelled_id);
            assert_focus(&mut harness, &state, &cancel, false);
            let queued_choose = state.shared_folders_fixture.as_ref().unwrap().target(&choose).unwrap();
            tab_to_additions(&mut harness, &state, &choose, false);
            activate(&mut harness, &mut state, &choose, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::ChooseUpload { upload: cancelled_id, share: available_key.clone() });
            assert_focus(&mut harness, &state, &cancel, false);
            activate(&mut harness, &mut state, &cancel, key::Named::Space);
            assert_intent(&state, &projection, sf::Operation::CancelUpload { upload: cancelled_id, share: available_key.clone() });
            let cancelled_intents = state.shared_folders_fixture_intents.clone();
            cancelled.source = Some(source.clone()); cancelled.confirmation = Some(OpaqueId::new());
            cancelled.choose_available = false; cancelled.add_available = true;
            cancelled.get_available = true; cancelled.close_available = true;
            projection.revision += 1; projection.screen = sf::Screen::AddFile(cancelled.clone());
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::AddFile(
                cancelled_id, cancelled.confirmation.unwrap())).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&cancel).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&choose).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::GetUpload(cancelled_id)).is_none());
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::CloseUpload(cancelled_id)).is_none());
            reject_files_target(&mut state, queued_choose, &projection, &cancelled_intents);
            fixed_upload_text(&mut harness, &state, "Cancelling this file addition...");
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.phase = sf::AddFilePhase::Cancelling;
            current.add_available = false; current.cancel_available = false; current.get_available = false;
            current.close_available = false; current.cleanup_pending = true;
            project(&mut harness, &mut state, projection.clone());
            assert!(state.shared_folders_fixture.as_ref().unwrap().dismiss().is_none());
            fixed_upload_text(&mut harness, &state, "Finishing cleanup...");
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.phase = sf::AddFilePhase::Cancelled;
            current.close_available = true;
            project(&mut harness, &mut state, projection.clone());
            fixed_upload_text(&mut harness, &state, "File addition cancelled.");
            fixed_upload_text(&mut harness, &state, "Cleanup pending.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Finishing cleanup..."),
                "a terminal result can retain cleanup debt after the attempt finishes");
            projection.revision += 1;
            let current = upload_mut(&mut projection);
            current.cleanup_pending = false; current.close_available = true;
            project(&mut harness, &mut state, projection.clone());
            fixed_upload_text(&mut harness, &state, "File addition cancelled.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value == "Cleanup pending."),
                "settled cleanup removes the retained-debt caption");
            let close = sf::Control::CloseUpload(cancelled_id);
            tab_to_additions(&mut harness, &state, &close, false);
            activate(&mut harness, &mut state, &close, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CloseUpload { upload: cancelled_id, share: available_key.clone() });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &check, true);
            // Independent terminal projection: Conflict is not an Added receipt.
            let conflict_id = OpaqueId::new();
            let mut conflict = upload;
            conflict.id = conflict_id; conflict.phase = sf::AddFilePhase::Conflict;
            conflict.add_available = false; conflict.cancel_available = false; conflict.close_available = true;
            projection.revision += 1; projection.screen = sf::Screen::AddFile(conflict);
            project(&mut harness, &mut state, projection.clone());
            let close = sf::Control::CloseUpload(conflict_id);
            assert_focus(&mut harness, &state, &close, false);
            fixed_upload_text(&mut harness, &state, "A file with this name already exists. It was not replaced.");
            assert!(!harness.inspect(&state).texts.iter().any(|(value, _)| value.starts_with("Added ·")));
            activate(&mut harness, &mut state, &close, key::Named::Enter);
            assert_intent(&state, &projection, sf::Operation::CloseUpload { upload: conflict_id, share: available_key.clone() });
            projection.revision += 1; projection.screen = sf::Screen::Overview;
            projection.addition_recovery = vec![
                sf::AdditionRecovery { key: available_key.clone(), name: "older-note.txt".into(), size: 12, committed: false, local_source_cleanup: false },
                sf::AdditionRecovery { key: available_key.clone(), name: "saved-receipt.txt".into(), size: 512, committed: true, local_source_cleanup: false },
                sf::AdditionRecovery { key: available_key.clone(), name: "Temporary file cleanup".into(), size: 0, committed: false, local_source_cleanup: true },
            ];
            let unrelated = key("unrelated-references", "e");
            projection.available.push(sf::AvailableShare { key: unrelated.clone(), name: "Unrelated folder".into(),
                device_name: "Other laptop".into(), issue: None, browse_available: true });
            project(&mut harness, &mut state, projection.clone());
            assert_focus(&mut harness, &state, &sf::Control::Refresh, false);
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&check).is_none(),
                "a cold record blocks another upload check for that exact share");
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::CheckAdditions(unrelated)).is_some());
            let cold = harness.inspect(&state);
            let notice = cold.texts.iter().find(|(value, _)| value == "Saved file-addition recovery: 3").unwrap().1;
            unified_visible(notice, Rectangle::with_size(harness.size), "saved recovery report");
            for expected in ["12 bytes · Outcome not confirmed", "512 bytes · Committed receipt saved"] {
                assert!(cold.texts.iter().any(|(value, _)| value == expected));
            }
            assert!(!cold.texts.iter().any(|(value, _)| value.starts_with("Added ·")));
            for expected in ["Temporary file cleanup is pending",
                "No file was uploaded. Refresh retries cleanup of the original empty temporary file."] {
                assert!(cold.texts.iter().any(|(value, _)| value == expected),
                    "local pre-Begin cleanup is not a remote outcome claim");
            }
            let body = observe_view(&mut harness, &state).scrolls[0].0;
            assert!(notice.y + notice.height <= body.y + 0.5, "saved recovery is visible above the entry scroller");
            assert!(state.shared_folders_fixture.as_ref().unwrap().target(&sf::Control::Browse(available_key.clone())).is_some());
            for old in [sf::Control::GetUpload(upload_id), sf::Control::CancelUpload(upload_id),
                sf::Control::CloseUpload(upload_id), sf::Control::AddFile(upload_id, confirmation)] {
                assert!(state.shared_folders_fixture.as_ref().unwrap().target(&old).is_none(),
                    "cold evidence cannot reconstruct an original upload action");
            }
            let recovery = projection.addition_recovery[0].clone();
            let details = sf::Control::AdditionRecoveryDetails(recovery);
            tab_to_additions(&mut harness, &state, &details, true);
            let cold_intents = state.shared_folders_fixture_intents.clone();
            activate(&mut harness, &mut state, &details, key::Named::Enter);
            assert_focus(&mut harness, &state, &details, true);
            assert_eq!(state.shared_folders_fixture_intents, cold_intents);
            assert_eq!(state.shared_folders_fixture_intents.len(), upload_intents + 10,
                "only original checks, source selection, explicit Add/Get/Cancel/Close emit owner intents");
            assert!(state.service_runtime.is_none() && state.swarm.is_none() && state.pending_operation.is_none());
        }
