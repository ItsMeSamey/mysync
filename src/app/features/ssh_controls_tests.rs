//! Actual management reducers/widgets; no Session, SDK or native permit fabricated.
use super::*;
use iced::advanced::widget::operation::Operation;
use iced::{Rectangle, Renderer, Size};
use iced_winit::accessibility::{SemanticGroup, SemanticRoleControl, SemanticText};
use std::any::Any;

#[test]
fn ssh_management_page_aba_revokes_targets_without_poll_churn() {
    let mut s = render_fixture(RenderFixture::Empty);
    let refresh = target(&s, &Message::Refresh).unwrap();
    let before = semantic_revision(&s);
    drop(update(&mut s, Message::Tick));
    assert!(before == semantic_revision(&s));
    drop(update(&mut s, Message::Page(Page::ThisDevice)));
    assert!(target(&s, &Message::Refresh).is_none());
    drop(update(&mut s, Message::Page(Page::Remote)));
    assert!(refresh.resolve(&s).is_none());
    let fresh = target(&s, &Message::Refresh).unwrap();
    drop(set_visible(&mut s, false));
    drop(set_visible(&mut s, true));
    assert!(fresh.resolve(&s).is_none());
}
#[test]
fn ssh_management_connect_binds_current_route_and_provider() {
    let mut s = render_fixture(RenderFixture::LegacySelected);
    let intent = ConnectIntent {
        context: s.context.clone().unwrap(),
        host: selected_host(&s).unwrap().clone(),
    };
    let queued = target(&s, &Message::Connect(intent.clone())).unwrap();
    assert!(matches!(
        queued.clone().resolve(&s),
        Some(Message::Connect(_))
    ));
    s.hosts[0].tunnel_id = "replacement-route".into();
    assert!(
        queued.resolve(&s).is_none(),
        "same service key is not same tunnel"
    );
    let duplicate = s.hosts[0].clone();
    s.hosts.push(duplicate);
    assert!(target(&s, &Message::Select(s.selected.clone().unwrap())).is_none());
    s.hosts.pop();
    let mut stale = intent;
    stale.context.generation += 1;
    assert!(target(&s, &Message::Connect(stale)).is_none());
    let refresh = target(&s, &Message::Refresh).unwrap();
    let mut replacement = s.context.clone().unwrap();
    replacement.endpoint.port = 1;
    drop(set_context(&mut s, Some(replacement)));
    assert!(
        refresh.resolve(&s).is_none(),
        "endpoint replacement with same public generation revokes lease"
    );
}
#[test]
fn ssh_management_closed_terminal_actions_follow_ordinary_reducer() {
    let mut s = render_fixture(RenderFixture::PtyOutput);
    let serial = s.terminal_serial;
    let first = render_fixture_input_error(&s, "first input error");
    drop(update(&mut s, first));
    let dismiss = target(&s, &Message::DismissError).unwrap();
    let before = semantic_revision(&s);
    let same = render_fixture_input_error(&s, "first input error");
    drop(update(&mut s, same));
    assert!(before == semantic_revision(&s));
    let second = render_fixture_input_error(&s, "replacement input error");
    drop(update(&mut s, second));
    assert!(
        dismiss.resolve(&s).is_none(),
        "old Dismiss cannot erase replacement feedback before redraw"
    );
    assert!(target(&s, &Message::Disconnect(serial)).is_none());
    let clear = target(&s, &Message::Clear(serial)).unwrap();
    let message = clear.resolve(&s).unwrap();
    drop(update(&mut s, message));
    assert!(s.terminal.plain_text().trim().is_empty());
    let back = target(&s, &Message::BackToShells(serial)).unwrap();
    let message = back.resolve(&s).unwrap();
    drop(update(&mut s, message));
    assert!(s.last_host.is_none());
    assert!(target(&s, &Message::Clear(serial)).is_none());
}
#[test]
fn ssh_management_cleanup_retry_preserves_existing_fixture_admission() {
    let mut s = cleanup_widget_fixture("Owned cleanup requires retry");
    let retry = target(&s, &Message::RetryCleanup(vec![])).unwrap();
    let message = retry.resolve(&s).unwrap();
    drop(update(&mut s, message));
    assert_eq!(cleanup_fixture_retry_count(&s), 1);
    assert!(target(&s, &Message::RetryCleanup(vec![])).is_none());
}
#[derive(Default)]
struct Probe {
    controls: Vec<(String, ControlRole, bool, Option<bool>)>,
    groups: Vec<String>,
    text: Vec<String>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
        if let Some(c) = value.downcast_ref::<SemanticRoleControl>() {
            self.controls.push((
                c.control.label.clone(),
                c.role,
                c.control.enabled,
                c.selected,
            ));
        }
        if let Some(g) = value.downcast_ref::<SemanticGroup>() {
            self.groups.push(g.label.clone());
        }
        if let Some(t) = value.downcast_ref::<SemanticText>() {
            self.text.push(t.value.clone());
        }
    }
}
fn inspect(s: &State, owner: Option<&Accessibility>, size: Size, renderer: &mut Renderer) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        view_with_controls(s, None, owner),
        size,
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut p = Probe::default();
    ui.operate(renderer, &mut p);
    p
}
#[test]
fn actual_ssh_management_widget_exposes_tabs_rows_disabled_refresh_and_status() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut renderer = runtime
        .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
    let owner = Accessibility::new();
    for size in [Size::new(520.0, 480.0), Size::new(900.0, 800.0)] {
        let loading = render_fixture(RenderFixture::Loading);
        let p = inspect(&loading, Some(&owner), size, &mut renderer);
        assert!(p.controls.iter().any(|(n, r, e, s)| n == "Remote shells"
            && *r == ControlRole::Tab
            && !*e
            && *s == Some(true)));
        assert!(p.controls.iter().any(|(n, r, e, s)| n == "This device"
            && *r == ControlRole::Tab
            && *e
            && *s == Some(false)));
        assert!(p.controls.iter().any(|(n, _, e, _)| n == "Refresh" && !*e));
        assert!(p.text.iter().any(|t| t.starts_with("Loading shells")));
        let selected = render_fixture(RenderFixture::LegacySelected);
        let p = inspect(&selected, Some(&owner), size, &mut renderer);
        assert!(
            p.controls
                .iter()
                .any(|(n, r, e, s)| n.contains("Development shell")
                    && *r == ControlRole::ListItem
                    && *e
                    && *s == Some(true))
        );
        assert!(
            p.controls
                .iter()
                .any(|(n, _, e, _)| n == "Open command stream" && *e)
        );
        assert!(p.groups.iter().any(|g| g == "Shell location"));
        assert!(
            p.text
                .iter()
                .any(|t| t.contains("terminal resize are unavailable"))
        );
        let plain = inspect(&selected, None, size, &mut renderer);
        assert!(
            plain.controls.is_empty(),
            "optional management publisher leaves legacy keyboard controls intact"
        );
    }
}
