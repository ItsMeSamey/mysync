//! Prepared actual-tree/reducer tests. Not executed by source preparation.
//! This module lives under semantics so epoch assertions exercise its real gate.
use super::super::{self as app, Message, Modal, Screen, Tab, management};
use super::*;
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionRequestRecord, ConnectionStatus,
    DevicePairingRequestRecord, DeviceRecord, GroupMember, GroupRecord, GroupRole, ResourceKey,
    ResourceKind, ResourceRecord,
};
use iced_winit::accessibility::SemanticText;
use management::Target as M;
use std::any::Any;

fn state(tab: Tab) -> app::State {
    let mut state = app::empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.tab = tab;
    state.public_key = "aa".repeat(32);
    state.snapshot.local_public_key = state.public_key.clone();
    state.snapshot_loaded = true;
    state
}
fn group_state() -> app::State {
    let mut state = state(Tab::People);
    state.snapshot.people.push(AccountRecord {
        public_key: "bb".repeat(32),
        display_name: Some("Bob".into()),
        status: ConnectionStatus::Connected,
        connected_at: Some(1),
    });
    state.snapshot.groups.push(GroupRecord {
        id: "group".into(),
        name: "Team".into(),
        created_at: 1,
        resources: Vec::new(),
        members: vec![
            GroupMember {
                public_key: state.public_key.clone(),
                role: GroupRole::Admin,
            },
            GroupMember {
                public_key: "bb".repeat(32),
                role: GroupRole::Member,
            },
        ],
    });
    state.selected_social = Some(app::SocialSelection::Group("group".into()));
    state
}
fn device(id: &str, current: bool, revoked: bool) -> DeviceRecord {
    DeviceRecord {
        id: id.into(),
        name: id.into(),
        platform: "Linux".into(),
        current,
        revoked,
        added_at: 1,
        last_seen_at: 2,
    }
}
type ObservedControl = (
    String,
    bool,
    bool,
    OpaqueId,
    OpaqueId,
    ControlRole,
    Option<bool>,
);

#[derive(Default)]
struct Probe {
    controls: Vec<ObservedControl>,
    text: Vec<String>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
        if let Some(v) = value.downcast_ref::<SemanticRoleControl>() {
            self.controls.push((
                v.control.label.clone(),
                v.control.enabled,
                v.control.focused,
                v.control.identity,
                v.control.occurrence,
                v.role,
                v.toggled,
            ));
        }
        if let Some(v) = value.downcast_ref::<SemanticText>() {
            self.text.push(v.value.clone());
        }
    }
}
fn renderer() -> Renderer {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("existing CPU renderer")
}
fn inspect(
    state: &app::State,
    size: Size,
    renderer: &mut Renderer,
    cache: iced_runtime::user_interface::Cache,
) -> (Probe, iced_runtime::user_interface::Cache) {
    let mut ui = iced_runtime::UserInterface::build(app::view(state), size, cache, renderer);
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    (probe, ui.into_cache())
}
fn snapshot(state: &mut app::State, value: app::service::UiSnapshot) {
    drop(app::update(state, Message::PeerPoll));
    let request = state
        .snapshot_request
        .clone()
        .expect("ordinary snapshot request");
    drop(app::update(
        state,
        Message::SnapshotLoaded {
            request,
            result: Ok(value),
        },
    ));
}

#[test]
fn actual_group_roles_preserve_radio_focus_and_normal_confirmation() {
    let mut renderer = renderer();
    let mut state = group_state();
    for size in [Size::new(520.0, 480.0), Size::new(1100.0, 800.0)] {
        let (probe, _) = inspect(&state, size, &mut renderer, Default::default());
        assert!(
            probe
                .controls
                .iter()
                .any(|c| c.0.starts_with("Read & write role for bb")
                    && c.1
                    && c.5 == ControlRole::RadioButton
                    && c.6 == Some(true))
        );
        assert!(
            probe
                .controls
                .iter()
                .any(|c| c.0.starts_with("Admin role for aa") && !c.1 && c.6 == Some(true))
        );
        assert!(
            probe
                .controls
                .iter()
                .any(|c| c.0 == "Delete group Team" && c.1)
        );
    }
    let action = M::DeleteGroup("group".into()).resolve(&state).unwrap();
    let key = Id::from(format!(
        "centeral-control-12:{}",
        app::keyboard_target(Some(&action))
    ));
    let mut ui = iced_runtime::UserInterface::build(
        app::view(&state),
        Size::new(1100.0, 800.0),
        Default::default(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut iced::advanced::widget::operation::focusable::focus::<()>(key),
    );
    let mut probe = Probe::default();
    ui.operate(&renderer, &mut probe);
    assert!(
        probe
            .controls
            .iter()
            .any(|c| c.0 == "Delete group Team" && c.2)
    );
    drop(ui);
    drop(app::update(&mut state, action));
    assert_eq!(state.modal, Some(Modal::ConfirmDestructive));
    assert!(
        matches!(state.pending_destructive,Some(app::DestructiveAction::DeleteGroup(ref id))if id=="group")
    );
    let (modal, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        modal
            .text
            .iter()
            .any(|t| t.contains("Group membership and group-based access grants will be removed."))
    );
    assert!(modal.text.iter().any(|t| t.contains("Group ID\ngroup")));
    assert!(
        !modal
            .controls
            .iter()
            .any(|c| c.0.starts_with("Read & write role"))
    );
    assert!(M::DeleteGroup("group".into()).resolve(&state).is_none());
}

#[test]
fn ordinary_poll_keeps_management_leases_but_permission_aba_revokes_before_render() {
    let mut renderer = renderer();
    let mut state = group_state();
    let original = state.snapshot.clone();
    let epoch = state.accessibility.epoch;
    let (before, cache) = inspect(
        &state,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    snapshot(&mut state, original.clone());
    assert!(state.accessibility.admit(epoch, || true));
    let (same, cache) = inspect(&state, Size::new(1100.0, 800.0), &mut renderer, cache);
    assert!(
        before
            .controls
            .iter()
            .any(|control| control.0.starts_with("Read & write role"))
    );
    for c in before
        .controls
        .iter()
        .filter(|c| c.0.starts_with("Read & write role") || c.0 == "Delete group Team")
    {
        assert!(same.controls.iter().any(|d| d.3 == c.3 && d.4 == c.4));
    }
    let mut changed = original.clone();
    changed.groups[0].members[0].role = GroupRole::Spectator;
    snapshot(&mut state, changed);
    assert!(M::DeleteGroup("group".into()).resolve(&state).is_none());
    assert!(
        !state
            .accessibility
            .admit(epoch, || panic!("old permission must not consume"))
    );
    snapshot(&mut state, original);
    assert!(M::DeleteGroup("group".into()).resolve(&state).is_some());
    assert!(
        !state
            .accessibility
            .admit(epoch, || panic!("ABA cannot revive permit"))
    );
    let (restored, _) = inspect(&state, Size::new(1100.0, 800.0), &mut renderer, cache);
    assert!(restored.controls.iter().any(|c| {
        c.0 == "Delete group Team"
            && c.1
            && c.4
                != before
                    .controls
                    .iter()
                    .find(|c| c.0 == "Delete group Team")
                    .unwrap()
                    .4
    }));
}

#[test]
fn member_and_resource_actions_recheck_current_membership_grant_and_selection() {
    let mut state = group_state();
    let member = "bb".repeat(32);
    assert!(matches!(
        M::Member("group".into(), member.clone(), false).resolve(&state),
        Some(Message::SetGroupMember(_, _, false))
    ));
    assert!(
        M::Member("group".into(), state.public_key.clone(), false)
            .resolve(&state)
            .is_none()
    );
    state.snapshot.groups[0].members.pop();
    assert!(
        M::Member("group".into(), member.clone(), false)
            .resolve(&state)
            .is_none()
    );
    assert!(
        M::Member("group".into(), member, true)
            .resolve(&state)
            .is_some()
    );
    state.tab = Tab::Apps;
    state.snapshot.apps.push(AppRecord {
        id: "notes".into(),
        display_name: "Notes".into(),
        protocols: Vec::new(),
    });
    state.selected_app = Some("notes".into());
    let key = ResourceKey {
        app_id: "notes".into(),
        resource_id: "files".into(),
    };
    state.snapshot.resources.push(ResourceRecord {
        key: key.clone(),
        display_name: "Files".into(),
        kind: ResourceKind::Hyperdrive,
        public_key: "cc".repeat(32),
        metadata: Default::default(),
    });
    let grant = M::Resource("notes".into(), "files".into(), "group".into(), true);
    assert!(matches!(
        grant.clone().resolve(&state),
        Some(Message::SetResourceShare(_, _, _, true))
    ));
    state.snapshot.groups[0].resources.push(key);
    assert!(grant.resolve(&state).is_none());
    assert!(
        M::Resource("notes".into(), "files".into(), "group".into(), false)
            .resolve(&state)
            .is_some()
    );
    state.selected_app = None;
    assert!(M::RemoveApp("notes".into()).resolve(&state).is_none());
}

#[test]
fn actual_request_search_pending_generation_and_duplicate_guards() {
    let mut renderer = renderer();
    let mut state = state(Tab::Account);
    state
        .snapshot
        .device_pairing_requests
        .push(DevicePairingRequestRecord {
            id: "pair".into(),
            device_name: "Work laptop".into(),
            platform: "Linux".into(),
            requested_at: 1,
            expires_at: u64::MAX,
        });
    state
        .snapshot
        .connection_requests
        .push(ConnectionRequestRecord {
            id: "incoming".into(),
            public_key: "bb".repeat(32),
            incoming: true,
            message: Some("Hello".into()),
            created_at: 1,
        });
    let (view, _) = inspect(
        &state,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        view.controls
            .iter()
            .any(|c| c.0 == "Approve device Work laptop (pair)" && c.1)
    );
    assert!(M::Pairing("pair".into(), true).resolve(&state).is_some());
    let epoch = state.accessibility.epoch;
    drop(app::update(
        &mut state,
        Message::AccountSearchChanged("other".into()),
    ));
    assert!(M::Pairing("pair".into(), true).resolve(&state).is_none());
    assert!(
        !state
            .accessibility
            .admit(epoch, || panic!("filtered target cannot consume"))
    );
    state.account_search.clear();
    state.snapshot_error = Some("stale".into());
    assert!(
        M::Connection("incoming".into(), true)
            .resolve(&state)
            .is_none()
    );
    state.snapshot_error = None;
    state.pending_operation = Some("Responding");
    assert!(M::Pairing("pair".into(), false).resolve(&state).is_none());
    state.pending_operation = None;
    let duplicate = state.snapshot.device_pairing_requests[0].clone();
    state.snapshot.device_pairing_requests.push(duplicate);
    assert!(M::Pairing("pair".into(), true).resolve(&state).is_none());
}

#[test]
fn actual_account_devices_preserve_current_revoked_and_modal_visibility() {
    let mut renderer = renderer();
    let mut state = state(Tab::Account);
    state.snapshot.devices = vec![
        device("current", true, false),
        device("linked", false, false),
        device("revoked", false, true),
    ];
    let original_devices = state.snapshot.devices.clone();
    let (view, _) = inspect(
        &state,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        !view
            .controls
            .iter()
            .any(|c| c.0.starts_with("Remove device")),
        "device lists expose Details rather than an ordinary destructive action"
    );
    for id in ["current", "linked", "revoked"] {
        assert!(M::RevokeDevice(id.into()).resolve(&state).is_none());
    }
    let current = app::device_details_binding(&state, &state.snapshot.devices[0]);
    drop(app::update(
        &mut state,
        Message::OpenModal(Modal::DeviceDetails(current.clone())),
    ));
    assert_eq!(state.modal, Some(Modal::DeviceDetails(current.clone())));
    assert!(!app::device_details_remove_current(&state, &current));
    assert!(
        DialogAction::RequestDeviceRemoval(current)
            .resolve(&state)
            .is_none()
    );
    let (current_view, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        !current_view
            .controls
            .iter()
            .any(|c| c.0.starts_with("Remove device"))
    );
    drop(app::update(&mut state, Message::CloseModal));
    let revoked = app::device_details_binding(&state, &state.snapshot.devices[2]);
    drop(app::update(
        &mut state,
        Message::OpenModal(Modal::DeviceDetails(revoked.clone())),
    ));
    assert!(state.modal.is_none());
    assert!(
        DialogAction::RequestDeviceRemoval(revoked)
            .resolve(&state)
            .is_none()
    );

    let linked = app::device_details_binding(&state, &state.snapshot.devices[1]);
    assert!(!app::device_details_remove_current(&state, &linked));
    drop(app::update(
        &mut state,
        Message::OpenModal(Modal::DeviceDetails(linked.clone())),
    ));
    assert!(app::device_details_remove_current(&state, &linked));
    let (details, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        details
            .controls
            .iter()
            .any(|c| c.0 == "Remove device linked (linked)" && c.1)
    );
    let action = DialogAction::RequestDeviceRemoval(linked.clone())
        .resolve(&state)
        .unwrap();
    assert!(matches!(&action, Message::RequestDeviceRemoval(actual) if actual == &linked));
    drop(app::update(&mut state, action));
    assert!(app::device_removal_confirmation_current(&state));
    assert_eq!(
        state.pending_destructive,
        Some(app::DestructiveAction::RevokeDevice("linked".into()))
    );
    let (view, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        view.text
            .iter()
            .any(|t| t.contains("must be paired again to return"))
    );
    assert!(view.controls.iter().any(|c| c.0 == "Revoke device"));
    assert!(
        !view
            .controls
            .iter()
            .any(|c| c.0.starts_with("Remove device"))
    );
    drop(app::update(&mut state, Message::CloseModal));
    assert_eq!(state.modal, Some(Modal::DeviceDetails(linked)));
    assert!(state.pending_destructive.is_none() && state.device_removal_review.is_none());
    assert_eq!(state.snapshot.devices, original_devices);
    assert!(state.pending_operation.is_none());
}

#[test]
fn copied_values_are_never_queued_and_recovery_tree_does_not_expose_secret() {
    let mut renderer = renderer();
    let mut state = state(Tab::Account);
    assert!(M::from_message(&Message::CopyText("private fixture".into())).is_none());
    assert!(M::from_message(&Message::CopyPairingCapability("protected fixture".into())).is_none());
    assert!(
        matches!(M::CopyAccount.resolve(&state),Some(Message::CopyText(value))if value==state.public_key)
    );
    state.modal = Some(Modal::ExportSecret);
    state.exported_secret = Some("0123456789abcdef".repeat(4));
    let (view, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        view.text
            .iter()
            .any(|t| t.contains("Anyone with this key controls the account"))
    );
    assert!(
        view.text
            .iter()
            .any(|t| t.contains("not exposed in the accessibility tree"))
    );
    assert!(
        !view
            .text
            .iter()
            .chain(view.controls.iter().map(|c| &c.0))
            .any(|t| t.contains("0123456789abcdef"))
    );
    assert!(matches!(
        Target::Dialog(DialogAction::CopySecret).resolve(&state),
        Some(Message::CopySecret)
    ));
    state.closing_window = Some(iced::window::Id::unique());
    assert!(
        Target::Dialog(DialogAction::CopySecret)
            .resolve(&state)
            .is_none()
    );
}

#[test]
fn actual_invite_replacement_invalidates_even_same_public_expiry_without_payload_context() {
    let mut state = state(Tab::Account);
    state.modal = Some(Modal::AddDevice);
    let invite = app::ProtocolDeviceInvite {
        account_public_key: state.public_key.clone(),
        device_public_key: "bb".repeat(32),
        code: "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(),
        expires_at: app::unix_millis() + 60_000,
        endpoints: Vec::new(),
    };
    state.current_invite = Some(app::DeviceInvite::from_protocol(invite.clone()).unwrap());
    let epoch = state.accessibility.epoch;
    drop(app::update(
        &mut state,
        Message::DeviceInviteCreated(Ok(invite)),
    ));
    assert!(
        !state
            .accessibility
            .admit(epoch, || panic!("replaced invite cannot consume"))
    );
    // Existing offline behavior stays non-actionable; no pretend online runtime.
    assert!(M::CopyCode.resolve(&state).is_none());
    assert!(M::CopyInvite.resolve(&state).is_none());
    let mut renderer = renderer();
    let (view, _) = inspect(
        &state,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        !view
            .controls
            .iter()
            .any(|c| c.0 == "Copy code" || c.0 == "Copy invite")
    );
    assert!(
        view.text
            .iter()
            .any(|t| t.contains("code and QR are hidden while offline"))
    );
    assert!(!view.text.iter().any(|t| t.contains("CNT-AAAA")));
}

#[test]
fn actual_home_shortcuts_and_runtime_retry_resolve_only_current_ordinary_paths() {
    let mut renderer = renderer();
    let mut state = state(Tab::Overview);
    for size in [Size::new(520.0, 480.0), Size::new(1100.0, 800.0)] {
        drop(app::update(&mut state, Message::Resized(size.width)));
        let (view, _) = inspect(&state, size, &mut renderer, Default::default());
        for label in [
            "Manage access",
            "Open files",
            "Open network services",
            "Retry now",
        ] {
            assert_eq!(
                view.controls.iter().filter(|c| c.0 == label && c.1).count(),
                1,
                "one enabled home action at {size:?}: {label}"
            );
        }
        // SSH and desktop sessions belong to external clients. The current
        // home links lead to People, Files, and Network instead.
        for old_label in [
            "Open SSH",
            "Open tunnels",
            "Open desktops",
            "Connect to an account",
        ] {
            assert!(!view.controls.iter().any(|c| c.0 == old_label));
        }
        for tab in [Tab::People, Tab::Files, Tab::Tunnels] {
            assert!(matches!(
                Target::Navigate(tab).resolve(&state),
                Some(Message::TabChanged(current)) if current == tab
            ));
        }
    }
    assert!(matches!(
        M::RetryRuntime.resolve(&state),
        Some(Message::RetryRuntime)
    ));
    state.swarm_starting = true;
    assert!(M::RetryRuntime.resolve(&state).is_none());
    state.swarm_starting = false;
    state.feature_shutdown_report = Some("old shutdown guidance".into());
    let action = M::DismissFeatureReport.resolve(&state).unwrap();
    drop(app::update(&mut state, action));
    assert!(state.feature_shutdown_report.is_none());
}

#[test]
fn lifecycle_scopes_keep_ordinary_rejections_and_scroll_bounds() {
    let mut state = state(Tab::Account);
    state.status = Some(("long visible status".into(), false));
    state.dashboard_status_scroll.content_height = 400.0;
    state.dashboard_status_scroll.viewport_height = 80.0;
    state.dashboard_status_scroll.y = 0.0;
    assert!(M::ScrollStatus(true).resolve(&state).is_none());
    assert!(matches!(
        M::ScrollStatus(false).resolve(&state),
        Some(Message::ScrollDashboardStatus(false))
    ));
    state.modal = Some(Modal::ConfirmLogout);
    assert!(M::ScrollStatus(false).resolve(&state).is_none());
    state.modal = None;
    state.navigation_open = true;
    assert!(M::CopyAccount.resolve(&state).is_none());
    state.navigation_open = false;
    state.closing_window = Some(iced::window::Id::unique());
    assert!(M::CopyAccount.resolve(&state).is_none());
    #[cfg(feature = "legacy-client-regressions")]
    {
        state.exit_release_notice = true;
        // A visible waiting phase does not fabricate a decision or bypass release debt.
        assert!(M::RetryRelease.resolve(&state).is_none());
        assert!(M::QuitRelease.resolve(&state).is_none());
        let mut renderer = renderer();
        let (view, _) = inspect(
            &state,
            Size::new(520.0, 480.0),
            &mut renderer,
            Default::default(),
        );
        assert!(view.controls.iter().any(|c| c.0 == "Quit anyway" && !c.1));
        assert!(
            view.text
                .iter()
                .any(|t| t.contains("Finishing input release"))
        );
    }
}

#[test]
fn actual_tunnel_acl_buttons_reconstruct_only_current_account_and_group_grants() {
    use centeral_sdk::protocol::{
        Target as Grant, TunnelEndpointProtocol, TunnelRecord, TunnelTransport,
    };
    let mut state = group_state();
    state.tab = Tab::AppTunnels;
    state.selected_tunnel = Some(("owner".into(), "tunnel".into()));
    state.snapshot.tunnels.push(TunnelRecord {
        owner_app: "owner".into(),
        id: "tunnel".into(),
        display_name: "Web service".into(),
        endpoint_protocol: TunnelEndpointProtocol::Raw,
        transport: TunnelTransport::Tcp,
        host: "127.0.0.1".into(),
        port: 8080,
        allowed: Vec::new(),
    });
    let mut renderer = renderer();
    let (view, _) = inspect(
        &state,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        view.controls
            .iter()
            .any(|c| c.0.starts_with("Grant access: Bob") && c.1)
    );
    assert!(
        view.controls
            .iter()
            .any(|c| c.0.starts_with("Grant access: Team") && c.1)
    );
    let target = M::TunnelGroup("owner".into(), "tunnel".into(), "group".into(), true);
    assert!(
        matches!(target.clone().resolve(&state),Some(Message::SetTunnelAccess(_,_,Grant::Group{group_id},true))if group_id=="group")
    );
    state.snapshot.tunnels[0].allowed.push(Grant::Group {
        group_id: "group".into(),
    });
    assert!(target.resolve(&state).is_none());
    state.snapshot.people[0].status = ConnectionStatus::Blocked;
    assert!(
        M::TunnelAccount("owner".into(), "tunnel".into(), "bb".repeat(32), true)
            .resolve(&state)
            .is_none()
    );
    state.selected_tunnel = None;
    assert!(
        M::CloseTunnel("owner".into(), "tunnel".into())
            .resolve(&state)
            .is_none()
    );
}

#[test]
fn actual_request_replacement_and_provider_changes_revoke_before_frame() {
    let mut state = state(Tab::Account);
    state
        .snapshot
        .connection_requests
        .push(ConnectionRequestRecord {
            id: "request".into(),
            public_key: "bb".repeat(32),
            incoming: true,
            message: Some("Hello".into()),
            created_at: 1,
        });
    let old = state.snapshot.clone();
    let epoch = state.accessibility.epoch;
    let mut changed = old.clone();
    changed.connection_requests[0].created_at = 2;
    snapshot(&mut state, changed);
    assert!(
        !state
            .accessibility
            .admit(epoch, || panic!("same ID is a new request lifetime"))
    );
    snapshot(&mut state, old);
    assert!(!state.accessibility.admit(epoch, || panic!("request ABA")));
    let context = super::context(&state);
    state.feature_generation += 1;
    assert!(context != super::context(&state));
    // A cancellation request carries only the public row ID; current provider,
    // request uniqueness and ordinary cancellation admission are reconstructed.
    assert!(
        M::CancelOutgoing("request".into())
            .resolve(&state)
            .is_none()
    );
    state.snapshot.connection_requests[0].incoming = false;
    assert!(
        M::CancelOutgoing("request".into())
            .resolve(&state)
            .is_none(),
        "no provider/runtime means no invented cancellation"
    );
}

#[test]
fn replacement_feedback_revokes_old_dismiss_and_status_occurrences() {
    let mut state = state(Tab::Overview);
    state.feature_shutdown_report = Some("Report A".into());
    let first = super::context(&state);
    assert!(M::DismissFeatureReport.resolve(&state).is_some());
    state.feature_shutdown_report = Some("Report B".into());
    assert!(
        first != super::context(&state),
        "same presence is not the same displayed report"
    );
    state.feature_shutdown_report = None;
    state.feature_error = Some("Error A".into());
    let first = super::context(&state);
    state.feature_error = Some("Error B".into());
    assert!(first != super::context(&state));
    state.feature_error = None;
    state.status = Some(("Status A".into(), false));
    let epoch = state.accessibility.epoch;
    drop(app::update(
        &mut state,
        Message::AsyncFinished(Err("Status B".into())),
    ));
    assert!(!state.accessibility.admit(epoch, || panic!(
        "ordinary replaced feedback cannot consume old permit"
    )));
}

#[test]
fn device_removal_requires_unique_id_across_current_and_revoked_records() {
    let mut state = state(Tab::Account);
    state.snapshot.devices = vec![device("same-id", false, false)];
    let binding = app::device_details_binding(&state, &state.snapshot.devices[0]);
    assert!(!app::device_details_remove_current(&state, &binding));
    drop(app::update(
        &mut state,
        Message::OpenModal(Modal::DeviceDetails(binding.clone())),
    ));
    assert!(app::device_details_remove_current(&state, &binding));
    assert!(
        matches!(DialogAction::RequestDeviceRemoval(binding.clone()).resolve(&state),
        Some(Message::RequestDeviceRemoval(actual)) if actual == binding)
    );
    for (current, revoked) in [(true, false), (false, true), (true, true), (false, false)] {
        state.snapshot.devices = vec![
            device("same-id", false, false),
            device("same-id", current, revoked),
        ];
        for reversed in [false, true] {
            if reversed {
                state.snapshot.devices.reverse();
            }
            assert!(
                !app::device_details_remove_current(&state, &binding),
                "duplicate identity must not authorize removal: current={current} revoked={revoked} reversed={reversed}"
            );
            assert!(
                DialogAction::RequestDeviceRemoval(binding.clone())
                    .resolve(&state)
                    .is_none()
            );
            let modal = state.modal.clone();
            drop(app::update(
                &mut state,
                Message::RequestDeviceRemoval(binding.clone()),
            ));
            assert_eq!(
                state.modal, modal,
                "the reducer must also reject an ambiguous queued target"
            );
            assert!(state.pending_destructive.is_none() && state.device_removal_review.is_none());
        }
    }
    state.snapshot.devices = vec![
        device("current", true, false),
        device("revoked", false, true),
        device("linked", false, false),
    ];
    for index in 0..state.snapshot.devices.len() {
        let binding = app::device_details_binding(&state, &state.snapshot.devices[index]);
        // Even an exact dialog identity cannot authorize current or revoked records.
        state.modal = Some(Modal::DeviceDetails(binding.clone()));
        let expected = index == 2;
        assert_eq!(
            app::device_details_remove_current(&state, &binding),
            expected
        );
        let action = DialogAction::RequestDeviceRemoval(binding.clone()).resolve(&state);
        if expected {
            assert!(
                matches!(action, Some(Message::RequestDeviceRemoval(actual)) if actual == binding)
            );
        } else {
            assert!(action.is_none());
            drop(app::update(
                &mut state,
                Message::RequestDeviceRemoval(binding.clone()),
            ));
            assert_eq!(state.modal, Some(Modal::DeviceDetails(binding)));
            assert!(state.pending_destructive.is_none() && state.device_removal_review.is_none());
        }
    }
    assert!(state.pending_operation.is_none());
}

#[test]
fn cleanup_retry_semantics_match_file_sending_and_internet_cleanup_controls() {
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    let owners = [false, true];
    #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
    let owners = [false];
    let mut renderer = renderer();
    for vpn in owners {
        for (owned, failed) in [(true, true), (true, false), (false, true)] {
            let mut state = state(Tab::Overview);
            state.feature_retirement = Some(app::FeatureRetirement::ExitAccount);
            if vpn {
                #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                {
                    state.network_vpn =
                        app::features::network_vpn::cleanup_semantic_fixture(owned, failed);
                }
            } else {
                state.transfers = app::features::transfers::cleanup_semantic_fixture(owned, failed);
            }
            let eligible = owned && failed;
            assert_eq!(
                matches!(
                    M::RetryCleanup.resolve(&state),
                    Some(Message::RetryFeatureShutdown)
                ),
                eligible
            );
            let (probe, _) = inspect(
                &state,
                Size::new(520.0, 480.0),
                &mut renderer,
                Default::default(),
            );
            assert_eq!(
                probe
                    .controls
                    .iter()
                    .any(|control| control.0 == "Retry cleanup" && control.1),
                eligible,
                "visible enabled semantic control must match exact owner/error projection; vpn={vpn}, owned={owned}, failed={failed}"
            );
            // A queued typed retry loses admission after ownership is gone,
            // even if a historical failure remains in a feature's report.
            state.transfers = app::features::transfers::State::default();
            state.network_vpn = app::features::network_vpn::State::default();
            assert!(M::RetryCleanup.resolve(&state).is_none());
            assert!(state.service_runtime.is_none() && state.swarm.is_none());
            assert!(state.pending_operation.is_none());
        }
    }
}
