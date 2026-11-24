use super::*;
use iced::advanced::widget::Id;
use iced::advanced::widget::operation::Operation;
use iced::{Rectangle, Renderer, Size};
use iced_winit::accessibility::SemanticRoleControl;
use std::any::Any;

type ControlObservation = (String, ControlRole, Option<bool>, Option<bool>, bool);

#[derive(Default)]
struct Probe(Vec<ControlObservation>);
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
        if let Some(node) = value.downcast_ref::<SemanticRoleControl>() {
            self.0.push((
                node.control.label.clone(),
                node.role,
                node.selected,
                node.toggled,
                node.control.enabled,
            ));
        }
    }
}

#[test]
fn actual_tunnels_widget_has_explicit_radio_selection_and_plain_primary_buttons() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("existing CPU renderer");
    let state = render_fixture(RenderFixture::Draft);
    let owner = Accessibility::new();
    for size in [Size::new(520.0, 480.0), Size::new(900.0, 800.0)] {
        let mut ui = iced_runtime::UserInterface::build(
            view(&state, &owner),
            size,
            iced_runtime::user_interface::Cache::default(),
            &mut renderer,
        );
        let mut probe = Probe::default();
        ui.operate(&renderer, &mut probe);
        let publish = probe
            .0
            .iter()
            .find(|node| node.0 == "Publish service")
            .unwrap();
        assert!(matches!(publish.1, ControlRole::Button));
        assert_eq!((publish.2, publish.3), (None, None));
        if size.height > 480.0 {
            for (name, selected) in [("TCP", true), ("UDP", false), ("Only my devices", true)] {
                let node = probe.0.iter().find(|node| node.0 == name).unwrap();
                assert!(matches!(node.1, ControlRole::RadioButton));
                assert_eq!((node.2, node.3), (None, Some(selected)));
            }
        }
    }
    // This real widget fixture deliberately owns no engine. Visual availability
    // never admits a positive operation or a semantic edit at the reducer.
    assert!(resolve_semantic(&state, target(&state, SemanticAction::Publish)).is_none());
    let field = semantic_field_target(&state, SemanticFieldId::Name).unwrap();
    assert_eq!(
        semantic_field_value(&state, &field),
        Some("Development server")
    );
    assert!(semantic_field_resolve(&state, field, "Rejected edit".into()).is_none());
}

const TCP_FORWARD: &str = "fixture-closed-forward";
const UDP_FORWARD: &str = "fixture-udp-forward";
const SHARED_ADDRESS: &str = "127.0.0.1:34897";

fn shared_forward_copy_fixture() -> State {
    let mut state = render_fixture_listening_forward();
    let mut sibling = state.snapshot.forwards[0].clone();
    sibling.id = UDP_FORWARD.into();
    sibling.transport = TunnelTransport::Udp;
    sibling.display_name = "Fixture UDP service".into();
    state.snapshot.forwards.push(sibling);

    // Use the ordinary admission gate with a synthetic, inert Engine handle.
    let context = state.desired.as_mut().unwrap();
    context.endpoint.token = "0".repeat(64);
    state.current = Some(context.clone());
    state.engine = Some(Engine::fixture_without_provider(context));
    state.presentation_override = None;
    assert!(state.accepts_actions());
    state
}

fn mounted_forward_copy(state: &State, forward: &str) -> (bool, Option<Message>) {
    use futures::FutureExt;
    use iced::mouse;

    struct CopyProbe {
        id: Id,
        observed: Option<(Rectangle, bool)>,
    }
    impl Operation for CopyProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, value: &mut dyn Any) {
            if id == Some(&self.id)
                && let Some(node) = value.downcast_ref::<SemanticRoleControl>()
            {
                assert_eq!(node.control.label, "Copy address");
                assert_eq!(node.control.enabled, node.control.activate.is_some());
                assert!(
                    self.observed
                        .replace((bounds, node.control.enabled))
                        .is_none()
                );
            }
        }
    }

    let mut renderer = <Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    )
    .now_or_never()
    .expect("CPU renderer initializes synchronously")
    .expect("existing CPU renderer");
    let owner = Accessibility::new();
    let mut ui = iced_runtime::UserInterface::build(
        view(state, &owner),
        Size::new(900.0, 800.0),
        iced_runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let mut probe = CopyProbe {
        id: Id::from(state.id(&format!("copy:{forward}"))),
        observed: None,
    };
    ui.operate(&renderer, &mut probe);
    let (bounds, semantic_enabled) = probe.observed.expect("selected row's mounted Copy address");
    let point = bounds.center();
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(point),
        &mut renderer,
        &mut iced::advanced::clipboard::Null,
        &mut messages,
    );
    assert!(
        messages.len() <= 1,
        "Copy address emits only its own action"
    );
    (semantic_enabled, messages.pop())
}

fn assert_copy_task(task: Task<Message>, address: &str) {
    use futures::{FutureExt, StreamExt};
    use iced_runtime::{Action, clipboard};

    assert_eq!(task.units(), 1);
    // Inspect the effect as data. No Iced runtime receives a clipboard action.
    let mut actions = iced_runtime::task::into_stream(task).expect("Copy address task");
    assert!(matches!(
        actions.next().now_or_never().expect("immediate Copy address task"),
        Some(Action::Clipboard(clipboard::Action::Write { contents, .. }))
            if contents == address
    ));
    assert!(
        actions
            .next()
            .now_or_never()
            .expect("no background work")
            .is_none()
    );
}

#[test]
fn shared_forward_copy_normal_action_stays_with_the_mounted_row() {
    let mut state = shared_forward_copy_fixture();
    let tcp = mounted_forward_copy(&state, TCP_FORWARD)
        .1
        .expect("TCP click");
    let udp = mounted_forward_copy(&state, UDP_FORWARD)
        .1
        .expect("UDP click");
    assert_copy_task(update(&mut state, tcp.clone()), SHARED_ADDRESS);
    assert_copy_task(update(&mut state, udp.clone()), SHARED_ADDRESS);

    let original = state.snapshot.forwards[0].clone();
    state.snapshot.forwards[0].status = "Closed at both ends".into();
    state.snapshot.forwards[0].address_available = false;
    let (semantic_enabled, closed_click) = mounted_forward_copy(&state, TCP_FORWARD);
    assert!(!semantic_enabled && closed_click.is_none());
    assert_eq!(
        update(&mut state, tcp.clone()).units(),
        0,
        "closed TCP cannot copy UDP's address"
    );
    assert_copy_task(update(&mut state, udp.clone()), SHARED_ADDRESS);

    state.snapshot.forwards[0] = original.clone();
    state.snapshot.forwards[0].port += 1;
    assert_eq!(
        update(&mut state, tcp.clone()).units(),
        0,
        "moved TCP cannot copy the old address"
    );
    let moved = mounted_forward_copy(&state, TCP_FORWARD)
        .1
        .expect("moved TCP click");
    assert_copy_task(update(&mut state, moved), "127.0.0.1:34898");

    // Uniqueness is by opaque ID, even when only one matching ID has the old address.
    state.snapshot.forwards.push(original);
    assert_eq!(
        update(&mut state, tcp.clone()).units(),
        0,
        "duplicate TCP ID is ambiguous"
    );
    state.snapshot.forwards.retain(|row| row.id != TCP_FORWARD);
    assert_eq!(
        update(&mut state, tcp).units(),
        0,
        "missing TCP cannot copy UDP's address"
    );
    assert_copy_task(update(&mut state, udp), SHARED_ADDRESS);
}

#[test]
fn shared_forward_copy_semantic_targets_preserve_row_and_rendered_address() {
    let mut state = shared_forward_copy_fixture();
    let (tcp_enabled, tcp) = mounted_forward_copy(&state, TCP_FORWARD);
    let (udp_enabled, udp) = mounted_forward_copy(&state, UDP_FORWARD);
    assert!(
        tcp_enabled && udp_enabled,
        "both mounted rows must publish a Copy address action"
    );
    let tcp = control_target(&state, &tcp.unwrap()).expect("mounted TCP target");
    let udp = control_target(&state, &udp.unwrap()).expect("mounted UDP target");
    assert_ne!(tcp, udp, "the shared address is not a row identity");
    let queued_tcp = resolve_semantic(&state, tcp.clone()).expect("bound TCP target");
    let queued_udp = resolve_semantic(&state, udp.clone()).expect("bound UDP target");
    assert_copy_task(update(&mut state, queued_tcp.clone()), SHARED_ADDRESS);
    assert_copy_task(update(&mut state, queued_udp.clone()), SHARED_ADDRESS);

    // Keep the same admission revision to exercise the target's own snapshot check.
    state.snapshot.forwards[0].address_available = false;
    assert!(resolve_semantic(&state, tcp.clone()).is_none());
    assert_eq!(update(&mut state, queued_tcp.clone()).units(), 0);
    assert!(resolve_semantic(&state, udp.clone()).is_some());

    state.snapshot.forwards[0].address_available = true;
    state.snapshot.forwards[0].port += 1;
    assert!(resolve_semantic(&state, tcp).is_none());
    assert_eq!(update(&mut state, queued_tcp).units(), 0);
    let queued_udp = resolve_semantic(&state, udp).expect("still-bound UDP target");
    assert_copy_task(update(&mut state, queued_udp), SHARED_ADDRESS);
}

#[test]
fn unchanged_tick_and_request_sequence_do_not_rotate_feature_admission() {
    let mut state = State::default();
    let before = admission_state(&state);
    state.sequence = 42;
    invalidate_if_changed(&mut state, before);
    assert_eq!(state.semantic_revision, 0);
    drop(update(&mut state, Message::Tick(0)));
    assert_eq!(state.semantic_revision, 0);
}

#[test]
fn actual_error_reducer_revokes_old_target_and_preserves_hidden_retry_gate() {
    let mut state = State {
        error: Some("Failure".into()),
        ..State::default()
    };
    let old = target(&state, SemanticAction::DismissError);
    let message = resolve_semantic(&state, old.clone()).unwrap();
    drop(update(&mut state, message));
    assert!(state.error.is_none());
    assert_eq!(state.semantic_revision, 1);
    assert!(resolve_semantic(&state, old).is_none());
    state.needs_retry = true;
    state.error = Some("Cleanup unfinished".into());
    assert!(resolve_semantic(&state, target(&state, SemanticAction::Retry)).is_none());
}

#[test]
fn provider_suspend_rotates_target_and_retains_only_normal_draft_state() {
    let mut state = render_fixture(RenderFixture::Draft);
    let old = target(&state, SemanticAction::CancelDraft);
    let draft = state.draft.clone();
    drop(suspend_context(&mut state));
    assert!(state.semantic_revision > old.revision);
    assert_eq!(state.draft, draft);
    assert!(resolve_semantic(&state, old).is_none());
}

#[test]
fn inventory_detects_replaced_tunnel_without_snapshot_sequence_churn() {
    let mut state = State::default();
    state.snapshot.remote.push(RemoteTunnel {
        account_id: "public-account".into(),
        device_id: "public-device".into(),
        service_id: "public-service".into(),
        tunnel_id: "old-tunnel".into(),
        display_name: "Fixture service".into(),
        transport: TunnelTransport::Tcp,
    });
    let before = admission_state(&state);
    state.snapshot.remote[0].display_name = "Renamed fixture".into();
    invalidate_if_changed(&mut state, before);
    assert_eq!(
        state.semantic_revision, 0,
        "bridge observes labels independently"
    );
    let before = admission_state(&state);
    state.snapshot.remote[0].tunnel_id = "replacement-tunnel".into();
    invalidate_if_changed(&mut state, before);
    assert_eq!(state.semantic_revision, 1);

    // Details only reveals identity already in this exact bound snapshot. It
    // must work without an Engine, without admitting Open or any Provider work.
    let remote = state.snapshot.remote[0].clone();
    let mut state = render_fixture(RenderFixture::Empty);
    state.presentation_override = None;
    state.snapshot.remote.push(remote.clone());
    assert!(state.engine.is_none());
    assert!(!state.ready());
    let details = |state: &State, row: &RemoteTunnel| {
        control_target(
            state,
            &state.action(Command::ToggleRemoteDetails(row.clone())),
        )
        .unwrap()
    };
    let key = format!(
        "details:{}:{}:{}",
        remote.account_id, remote.device_id, remote.service_id
    );
    let original = details(&state, &remote);
    assert_eq!(control_metadata(&state, &key).expanded, Some(false));
    let message = resolve_semantic(&state, original.clone()).unwrap();
    assert!(
        matches!(&message, Message::Action { command: Command::ToggleRemoteDetails(actual), .. } if actual == &remote)
    );
    let focus_task = update(&mut state, message);
    assert_eq!(
        focus_task.units(),
        1,
        "one same-control Widget focus task, no Engine operation"
    );
    drop(focus_task); // Source/state test; the real widget case executes this UI task.
    assert_eq!(state.expanded_remote_details.as_ref(), Some(&remote));
    assert_eq!(control_metadata(&state, &key).expanded, Some(true));
    assert!(
        resolve_semantic(&state, original).is_none(),
        "expansion revokes the prior semantic target"
    );
    let open = target(
        &state,
        SemanticAction::Open {
            account: remote.account_id.clone(),
            device: remote.device_id.clone(),
            service: remote.service_id.clone(),
            tunnel: remote.tunnel_id.clone(),
            transport: remote.transport,
        },
    );
    assert!(
        resolve_semantic(&state, open).is_none(),
        "local disclosure does not admit a listener"
    );

    // Even before a revision update, a queued disclosure cannot resolve against
    // missing, duplicated or replaced full records, including a renamed row.
    let current = details(&state, &remote);
    state.snapshot.remote.clear();
    assert!(resolve_semantic(&state, current.clone()).is_none());
    state.snapshot.remote = vec![remote.clone(), remote.clone()];
    assert!(resolve_semantic(&state, current.clone()).is_none());
    assert_eq!(control_metadata(&state, &key).expanded, None);
    state.snapshot.remote = vec![remote.clone()];
    state.snapshot.remote[0].display_name = "Changed after target creation".into();
    assert!(resolve_semantic(&state, current.clone()).is_none());
    state.snapshot.remote[0] = remote.clone();
    state.snapshot.remote[0].tunnel_id = "replacement-after-target".into();
    assert!(resolve_semantic(&state, current.clone()).is_none());
    state.snapshot.remote[0] = remote.clone();
    state.draft_open = true;
    assert!(resolve_semantic(&state, current.clone()).is_none());
    state.draft_open = false;
    state.current.as_mut().unwrap().generation += 1;
    assert!(resolve_semantic(&state, current.clone()).is_none());
    state.current = state.desired.clone();
    assert!(resolve_semantic(&state, current).is_some());

    // Exercise the existing pending-ticket gate without starting a Refresh or
    // executing IO. The widget fixture separately checks retained keyboard focus.
    let before = admission_state(&state);
    state.active = Some(Pending {
        request: 41,
        kind: JobKind::Refresh,
    });
    invalidate_if_changed(&mut state, before);
    assert_eq!(control_metadata(&state, &key).expanded, Some(true));
    assert!(resolve_semantic(&state, details(&state, &remote)).is_none());
    let blocked = state.action(Command::ToggleRemoteDetails(remote.clone()));
    assert_eq!(update(&mut state, blocked).units(), 0);
    assert_eq!(state.expanded_remote_details.as_ref(), Some(&remote));
    let before = admission_state(&state);
    assert_eq!(state.take_completion(40, Some(JobKind::Refresh)), None);
    assert!(state.active.is_some());
    assert_eq!(
        state.take_completion(41, Some(JobKind::Refresh)),
        Some(JobKind::Refresh)
    );
    invalidate_if_changed(&mut state, before);
    let message = resolve_semantic(&state, details(&state, &remote)).unwrap();
    let focus_task = update(&mut state, message);
    assert_eq!(
        focus_task.units(),
        1,
        "one same-control Widget focus task, no Engine operation"
    );
    drop(focus_task); // Source/state test; the real widget case executes this UI task.
    assert!(state.expanded_remote_details.is_none());
    assert_eq!(control_metadata(&state, &key).expanded, Some(false));

    let message = resolve_semantic(&state, details(&state, &remote)).unwrap();
    let focus_task = update(&mut state, message);
    assert_eq!(
        focus_task.units(),
        1,
        "one same-control Widget focus task, no Engine operation"
    );
    drop(focus_task); // Source/state test; the real widget case executes this UI task.
    let prior_account = details(&state, &remote);
    assert_eq!(set_context(&mut state, None).units(), 0);
    assert!(state.expanded_remote_details.is_none());
    assert!(resolve_semantic(&state, prior_account).is_none());
    assert!(state.engine.is_none() && state.active.is_none());
}

#[tokio::test]
async fn replaced_tunnels_validation_error_revokes_queued_dismiss_before_render() {
    fn assert_validation_reveal_only(task: Task<Message>) {
        use futures::{FutureExt, StreamExt};
        assert_eq!(
            task.units(),
            2,
            "only the existing focus and draft-scroll tasks"
        );
        let mut actions = iced_runtime::task::into_stream(task).expect("validation reveal tasks");
        let mut widgets = 0;
        while let Some(action) = actions
            .next()
            .now_or_never()
            .expect("validation rejection must return synchronous UI work")
        {
            assert!(
                matches!(action, iced_runtime::Action::Widget(_)),
                "validation rejection must not schedule Engine or output work"
            );
            widgets += 1;
        }
        assert_eq!(widgets, 2);
        // The real renderer regression executes these Widget operations and
        // checks feedback/focus geometry; this test checks semantic admission.
    }
    // An unbound presentation state cannot reach Publish validation. Keep this
    // guard explicit: the regression must not weaken admission to test feedback.
    let mut unbound = State {
        draft_open: true,
        error: Some("Earlier normal failure".into()),
        ..State::default()
    };
    let rejected = unbound.action(Command::Publish);
    assert_eq!(update(&mut unbound, rejected).units(), 0);
    assert_eq!(unbound.error.as_deref(), Some("Earlier normal failure"));
    assert!(!unbound.ready());

    crate::app::features::tunnels_core::provider_regressions::with_validation_engine(
        |context, engine| async move {
            let mut state = State {
                desired: Some(context.clone()),
                current: Some(context),
                engine: Some(engine),
                draft_open: true,
                error: Some("Earlier normal failure".into()),
                ..State::default()
            };
            assert!(state.ready());
            assert!(resolve_semantic(&state, target(&state, SemanticAction::Publish)).is_some());
            let old = target(&state, SemanticAction::DismissError);
            assert!(resolve_semantic(&state, old.clone()).is_some());
            let expected = validated_publish(&state).err().unwrap();
            assert_eq!(expected.message, "Enter a service name.");
            assert_eq!(expected.field, "name");
            assert_ne!(state.error.as_deref(), Some(expected.message));
            let draft = state.draft.clone();
            let sequence = state.sequence;
            let publications = serde_json::to_value(&state.snapshot.owned).unwrap();
            let before = state.semantic_revision;
            let publish = state.action(Command::Publish);
            let task = update(&mut state, publish);
            assert!(state.engine.is_some() && state.active.is_none());
            assert_eq!(
                state.sequence, sequence,
                "validation must not begin an Engine request"
            );
            assert_eq!(
                serde_json::to_value(&state.snapshot.owned).unwrap(),
                publications
            );
            assert_eq!(state.draft, draft);
            assert_validation_reveal_only(task);
            assert_eq!(state.error.as_deref(), Some(expected.message));
            assert_ne!(before, state.semantic_revision);
            assert!(
                resolve_semantic(&state, old).is_none(),
                "error A intent cannot dismiss unseen error B"
            );
            let current = target(&state, SemanticAction::DismissError);
            let same = state.semantic_revision;
            let publish = state.action(Command::Publish);
            let task = update(&mut state, publish);
            assert!(state.engine.is_some() && state.active.is_none());
            assert_eq!(
                state.sequence, sequence,
                "repeat validation still must not begin a request"
            );
            assert_eq!(
                serde_json::to_value(&state.snapshot.owned).unwrap(),
                publications
            );
            assert_eq!(state.draft, draft);
            assert_validation_reveal_only(task);
            assert_eq!(state.error.as_deref(), Some(expected.message));
            assert_eq!(same, state.semantic_revision);
            assert!(resolve_semantic(&state, current).is_some());
            assert!(state.engine.is_some() && state.active.is_none());
        },
    )
    .await;
}

#[tokio::test]
async fn udp_semantic_open_requires_current_unique_exact_transport_without_dispatch() {
    crate::app::features::tunnels_core::provider_regressions::with_validation_engine(
        |context, engine| async move {
            let mut state = State {
                desired: Some(context.clone()),
                current: Some(context),
                engine: Some(engine),
                ..State::default()
            };
            let remote = RemoteTunnel {
                account_id: "a".repeat(64),
                device_id: "fixture-device".into(),
                service_id: "b".repeat(32),
                tunnel_id: "c".repeat(32),
                display_name: "Fixture UDP".into(),
                transport: TunnelTransport::Udp,
            };
            state.snapshot.remote.push(remote.clone());
            let action = SemanticAction::Open {
                account: remote.account_id.clone(),
                device: remote.device_id.clone(),
                service: remote.service_id.clone(),
                tunnel: remote.tunnel_id.clone(),
                transport: TunnelTransport::Udp,
            };
            let intent = target(&state, action.clone());
            assert!(resolve_semantic(&state, intent.clone()).is_some());
            state.snapshot.remote[0].transport = TunnelTransport::Tcp;
            assert!(resolve_semantic(&state, intent.clone()).is_none());
            state.snapshot.remote[0] = remote.clone();
            state.snapshot.remote.push(remote);
            assert!(resolve_semantic(&state, intent.clone()).is_none());
            state.snapshot.remote.pop();
            assert!(
                state.active.is_none(),
                "resolving an action never dispatches a listener"
            );
            drop(suspend_context(&mut state));
            assert!(resolve_semantic(&state, intent).is_none());
        },
    )
    .await;
}
