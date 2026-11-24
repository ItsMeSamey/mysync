//! Prepared real-widget/reducer tests. Not executed by the source author.
use super::*;
use iced::advanced::widget::{Id, operation::Operation};
use iced::{Rectangle, Renderer, Size};
use iced_winit::accessibility::{OpaqueId, SemanticGroup, SemanticRoleControl, SemanticText};
use std::any::Any;

fn fixture(scene: WorkspaceTestScene) -> State {
    workspace_test_state(scene)
}
fn request(state: &State, message: &Message, slot: &str, compact: bool) -> Request {
    Request {
        scope: Arc::new(context(state)),
        target: target(message).expect("explicit local target"),
        slot: slot.into(),
        compact,
    }
}
#[derive(Default)]
struct Probe {
    controls: Vec<(String, bool, bool, OpaqueId, OpaqueId, Option<bool>)>,
    groups: Vec<String>,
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
                v.toggled,
            ));
        }
        if let Some(v) = value.downcast_ref::<SemanticGroup>() {
            self.groups.push(v.label.clone());
        }
        if let Some(v) = value.downcast_ref::<SemanticText>() {
            self.text.push(v.value.clone());
        }
    }
}
fn renderer() -> Renderer {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("existing CPU renderer")
}
fn inspect(
    state: &State,
    owner: &Accessibility,
    size: Size,
    renderer: &mut Renderer,
    cache: iced_runtime::user_interface::Cache,
) -> (Probe, iced_runtime::user_interface::Cache) {
    let mut ui = iced_runtime::UserInterface::build(
        view_with_accessibility(state, owner),
        size,
        cache,
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    (probe, ui.into_cache())
}
fn control<'a>(
    probe: &'a Probe,
    name: &str,
) -> &'a (String, bool, bool, OpaqueId, OpaqueId, Option<bool>) {
    probe
        .controls
        .iter()
        .find(|v| v.0 == name)
        .unwrap_or_else(|| panic!("missing {name}"))
}

#[test]
fn actual_workspace_controls_follow_679_680_compact_hidden_branch() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let state = fixture(WorkspaceTestScene::ActiveViewer);
    for width in [520.0, 679.0, 680.0, 1100.0] {
        let (probe, _) = inspect(
            &state,
            &owner,
            Size::new(width, 480.0),
            &mut renderer,
            Default::default(),
        );
        assert!(control(&probe, "Stop").1);
        assert!(control(&probe, "Pause control").1);
        assert_eq!(
            probe
                .controls
                .iter()
                .any(|v| v.0.contains("Fixture workstation")),
            width >= 680.0
        );
        assert_eq!(
            probe.controls.iter().any(|v| v.0 == "Refresh devices"),
            width >= 680.0
        );
        if width >= 680.0 {
            assert!(!control(&probe, "View desktop").1);
        }
        assert!(
            probe
                .groups
                .iter()
                .any(|v| v.starts_with("Remote desktop viewport."))
        );
    }
}

#[test]
fn actual_idle_widget_enabled_selected_and_toggle_states_match_original_gates() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let mut state = fixture(WorkspaceTestScene::IdleChoices);
    let (before, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(!control(&before, "View desktop").1);
    assert!(!control(&before, "Share this screen").1);
    assert_eq!(control(&before, "Direct").5, Some(true));
    assert_eq!(
        control(&before, "Request keyboard and mouse control").5,
        Some(false)
    );
    let peer = state.snapshot.peers[0].clone();
    let ordinary = resolve(
        &state,
        request(
            &state,
            &Message::SelectPeer(peer),
            "peer-render-fixture-peer",
            false,
        ),
    )
    .unwrap();
    drop(update(&mut state, ordinary));
    let source = state.snapshot.capture_sources[0].clone();
    let ordinary = resolve(
        &state,
        request(
            &state,
            &Message::SelectSource(source),
            "source-fixture-screen",
            false,
        ),
    )
    .unwrap();
    drop(update(&mut state, ordinary));
    let (after, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(control(&after, "View desktop").1 && control(&after, "Share this screen").1);
    assert_eq!(control(&after, "Fixture screen").5, Some(true));
    state.commands.insert(9);
    assert!(
        resolve(
            &state,
            request(&state, &Message::RequestView(1), "view", false)
        )
        .is_none()
    );
    let (pending, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(!control(&pending, "View desktop").1);
}

#[test]
fn actual_poll_frames_and_metrics_preserve_control_occurrences() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let mut state = fixture(WorkspaceTestScene::ActiveViewer);
    let before = context(&state);
    let queued = request(
        &state,
        &Message::Stop(session_stamp(&state).unwrap()),
        "stop",
        false,
    );
    let (first, cache) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    let mut next = state.snapshot.clone();
    next.actual_fps = Some(17.0);
    next.network_rtt_ms = Some(120);
    next.codec = Some("changed metric".into());
    next.frame.as_mut().unwrap().sequence += 1;
    let pending = state.controller.as_ref().unwrap().0.clone();
    state.controller = Some((pending, Arc::new(WorkspaceTestController(next))));
    drop(update(&mut state, Message::Poll));
    assert!(context(&state) == before);
    assert!(matches!(resolve(&state, queued), Some(Message::Stop(_))));
    let (later, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        cache,
    );
    assert_eq!(first.controls, later.controls);
}

#[test]
fn stale_workspace_session_and_control_activation_reject_before_ordinary_reducer() {
    let mut state = fixture(WorkspaceTestScene::ActiveViewer);
    let queued = request(
        &state,
        &Message::Stop(session_stamp(&state).unwrap()),
        "stop",
        false,
    );
    state.snapshot.session_generation += 1;
    assert!(resolve(&state, queued).is_none());
    let queued = request(
        &state,
        &Message::PauseControl(session_stamp(&state).unwrap()),
        "pause-control",
        false,
    );
    state.control_activation += 1;
    assert!(resolve(&state, queued).is_none());
    let queued = request(
        &state,
        &Message::Stop(session_stamp(&state).unwrap()),
        "stop",
        false,
    );
    state.controller.as_mut().unwrap().0.id += 1;
    assert!(resolve(&state, queued).is_none());
}

#[test]
fn incoming_lifetime_and_offering_control_gates_match_real_view() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let mut state = fixture(WorkspaceTestScene::IdleChoices);
    state.snapshot.incoming.push(Incoming {
        id: "request".into(),
        peer: state.snapshot.peers[0].clone(),
        wants_control: true,
        offering: false,
        route: RouteChoice::Direct,
    });
    let allow = Message::Accept(1, "request".into(), false);
    assert!(
        resolve(
            &state,
            request(&state, &allow, "accept-view-request", false)
        )
        .is_none()
    );
    let (no_source, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(!control(&no_source, "Allow viewing").1);
    state.snapshot.capabilities.uses_system_picker = true;
    let queued = request(&state, &allow, "accept-view-request", false);
    assert!(matches!(
        resolve(&state, queued.clone()),
        Some(Message::Accept(_, _, false))
    ));
    let (picker, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(control(&picker, "Allow viewing").1);
    assert!(
        picker
            .groups
            .iter()
            .any(|v| v.contains("wants to view and control"))
    );
    state.snapshot.incoming[0].offering = true;
    assert!(resolve(&state, queued).is_none());
    state.snapshot.incoming.clear();
    assert!(
        resolve(
            &state,
            request(&state, &allow, "accept-view-request", false)
        )
        .is_none()
    );
}

#[test]
fn consumed_sources_and_release_debt_cannot_be_bypassed_by_semantic_share() {
    let mut state = fixture(WorkspaceTestScene::IdleChoices);
    state.selected_peer = Some(state.snapshot.peers[0].clone());
    state.selected_source = Some(state.snapshot.capture_sources[0].clone());
    let queued = request(&state, &Message::Share(1), "share", false);
    state.backend_unjoined = true;
    assert!(resolve(&state, queued).is_none());
    assert!(resolve(&state, request(&state, &Message::Share(1), "share", false)).is_none());
    assert!(matches!(
        resolve(
            &state,
            request(&state, &Message::RequestView(1), "view", false)
        ),
        Some(Message::RequestView(_))
    ));
    state.backend_unjoined = false;
    state.consumed_sources.insert("fixture-screen".into());
    assert!(resolve(&state, request(&state, &Message::Share(1), "share", false)).is_none());
    let source = state.snapshot.capture_sources[0].clone();
    assert!(
        resolve(
            &state,
            request(
                &state,
                &Message::SelectSource(source),
                "source-fixture-screen",
                false
            )
        )
        .is_none()
    );
}

#[test]
fn semantic_focus_uses_the_original_keyboard_control_and_has_no_remote_proxy() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let state = fixture(WorkspaceTestScene::ActiveViewer);
    let mut ui = iced_runtime::UserInterface::build(
        view_with_accessibility(&state, &owner),
        Size::new(520.0, 480.0),
        Default::default(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut iced::advanced::widget::operation::focusable::focus::<()>(Id::new(
            "centeral-desktops-stop",
        )),
    );
    let mut probe = Probe::default();
    ui.operate(&renderer, &mut probe);
    assert!(control(&probe, "Stop").2);
    assert!(
        target(&Message::Input(
            session_stamp(&state).unwrap(),
            ViewInput::Key {
                evdev: 30,
                pressed: true
            }
        ))
        .is_none()
    );
    assert!(
        target(&Message::Input(
            session_stamp(&state).unwrap(),
            ViewInput::CommittedText("private".into())
        ))
        .is_none()
    );
}

#[test]
fn hidden_or_unfocused_feature_rejects_stale_control_request() {
    let mut state = fixture(WorkspaceTestScene::ActiveViewer);
    let queued = request(
        &state,
        &Message::Stop(session_stamp(&state).unwrap()),
        "stop",
        false,
    );
    state.visible = false;
    assert!(resolve(&state, queued).is_none());
    state.visible = true;
    state.local_control = false;
    state.snapshot.control = ControlState::Available;
    let resume = request(
        &state,
        &Message::ResumeControl(session_stamp(&state).unwrap()),
        "resume-control",
        false,
    );
    state.focused = false;
    assert!(resolve(&state, resume).is_none());
    assert!(
        resolve(
            &state,
            request(
                &state,
                &Message::ResumeControl(session_stamp(&state).unwrap()),
                "resume-control",
                false
            )
        )
        .is_none()
    );
}

#[test]
fn actual_long_error_and_cleanup_guidance_are_exposed_in_full() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let mut state = fixture(WorkspaceTestScene::IdleError);
    state.cleanup_error = Some("Previous desktop cleanup failed. CLEANUP_ERROR_TAIL".into());
    state.cleanup_warning = Some("Old release warning. CLEANUP_WARNING_TAIL".into());
    state.backend_cleanup_error = Some("Retry releasing local input. RELEASE_ERROR_TAIL".into());
    state.backend_unjoined = true;
    state.snapshot.capabilities.view_unavailable =
        Some("Viewing unavailable until permission. VIEW_REASON_TAIL".into());
    state.snapshot.capabilities.share_unavailable =
        Some("Sharing unavailable until capture. SHARE_REASON_TAIL".into());
    for width in [520.0, 1100.0] {
        let (probe, _) = inspect(
            &state,
            &owner,
            Size::new(width, 480.0),
            &mut renderer,
            Default::default(),
        );
        for tail in [
            "DESKTOPS_ERROR_TAIL",
            "CLEANUP_ERROR_TAIL",
            "CLEANUP_WARNING_TAIL",
            "RELEASE_ERROR_TAIL",
            "VIEW_REASON_TAIL",
            "SHARE_REASON_TAIL",
        ] {
            assert!(
                probe.text.iter().any(|value| value.contains(tail)),
                "missing full guidance {tail}"
            );
        }
        assert!(probe.text.iter().any(|v| v
            == "Viewing remains available. Release the previous controls before sharing again."));
    }
}

#[test]
fn actual_loading_empty_picker_and_waiting_instructions_have_semantics() {
    let owner = Accessibility::new();
    let mut renderer = renderer();
    let mut state = fixture(WorkspaceTestScene::IdleChoices);
    state.snapshot.peers.clear();
    let (empty, _) = inspect(
        &state,
        &owner,
        Size::new(1100.0, 800.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        empty
            .text
            .iter()
            .any(|v| v.starts_with("No desktops are responding."))
    );
    state.controller = None;
    state.attaching.insert(3, state.context.clone().unwrap());
    let (loading, _) = inspect(
        &state,
        &owner,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        loading
            .text
            .iter()
            .any(|v| v == "Loading your connected devices...")
    );
    state.attaching.clear();
    state.context = None;
    let (account, _) = inspect(
        &state,
        &owner,
        Size::new(520.0, 480.0),
        &mut renderer,
        Default::default(),
    );
    assert!(
        account
            .text
            .iter()
            .any(|v| v == "Open your account to connect to a desktop.")
    );
    for (phase, expected) in [
        (
            Phase::SelectingSource,
            "Use the system picker to choose what you share.",
        ),
        (
            Phase::AwaitingFrame,
            "The session is connected. Waiting for a decoded video frame.",
        ),
    ] {
        let mut state = fixture(WorkspaceTestScene::ActiveViewer);
        state.snapshot.phase = phase;
        state.snapshot.frame = None;
        let (probe, _) = inspect(
            &state,
            &owner,
            Size::new(520.0, 480.0),
            &mut renderer,
            Default::default(),
        );
        assert!(probe.text.iter().any(|v| v == expected));
    }
}
