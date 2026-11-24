//! Prepared real-widget/real-feature checks. No native service or fabricated permit.
use super::super as ssh;
use super::*;
use iced_winit::accessibility::{FieldSelection, FieldValue};
use std::{any::Any, sync::Arc};

#[derive(Default)]
struct Probe {
    documents: Vec<(DocumentViewport, bool, bool, Rectangle)>,
    editors: Vec<(FieldValue, Option<FieldSelection>, bool, Rectangle)>,
    current: Vec<command_selection::CurrentEditor>,
    toggles: Vec<(Option<bool>, bool, Rectangle)>,
    sends: Vec<(bool, Rectangle)>,
    input_controls: Vec<(String, bool)>,
    focusable_bounds: Vec<(Id, Rectangle)>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
        if let Some(id) = id {
            self.focusable_bounds.push((id.clone(), bounds));
        }
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(document) = state.downcast_ref::<SemanticDocument>() {
            self.documents.push((
                document.viewport.clone(),
                document.announcements,
                document.act.is_some(),
                bounds,
            ));
        }
        if let Some(field) = state.downcast_ref::<SemanticField>() {
            self.editors.push((
                field.value.clone(),
                field.selection,
                field.edit.is_some(),
                bounds,
            ));
        }
        if let Some(current) = state.downcast_ref::<command_selection::CurrentEditor>() {
            self.current.push(command_selection::CurrentEditor {
                scope: current.scope,
                app_epoch: current.app_epoch,
                identity: current.identity,
                occurrence: current.occurrence,
                enabled: current.enabled,
                snapshot: current.snapshot.clone(),
            });
        }
        if let Some(toggle) = state.downcast_ref::<SemanticRoleControl>() {
            self.toggles
                .push((toggle.toggled, toggle.control.activate.is_some(), bounds));
        }
        if let Some(control) = state.downcast_ref::<SemanticControl>() {
            if ["Send command", "Send blank line", "Finish input"].contains(&control.label.as_str())
            {
                self.input_controls
                    .push((control.label.clone(), control.enabled));
            }
            if control.label == "Send command" {
                self.sends.push((control.enabled, bounds));
            }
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
fn access() -> Access {
    Access {
        epoch: OpaqueId::new(),
        publish: Arc::new(|_, _| false),
        live: Arc::new(|_| true),
    }
}
fn inspect(state: &ssh::State, renderer: &mut Renderer, access: &Access) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        ssh::view_accessible(state, Some(access)),
        Size::new(520.0, 480.0),
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    probe
}
#[test]
fn actual_legacy_view_exports_real_editor_output_and_disabled_disconnected_send() {
    let mut state = ssh::render_fixture(ssh::RenderFixture::LegacyOutput);
    command::update(
        &mut state.command,
        command::Message::Edit(iced::widget::text_editor::Action::Edit(
            iced::widget::text_editor::Edit::Paste(Arc::new("a界\nz".into())),
        )),
    )
    .unwrap();
    let probe = inspect(&state, &mut renderer(), &access());
    assert_eq!(probe.documents.len(), 1);
    assert_eq!(probe.editors.len(), 1);
    assert_eq!(probe.current.len(), 1);
    assert!(matches!(&probe.editors[0].0, FieldValue::Text { value, .. } if value == "a界\nz"));
    assert!(probe.editors[0].2); // Local draft remains editable after disconnect.
    assert_eq!(probe.sends.len(), 1);
    assert!(!probe.sends[0].0);
    assert_eq!(probe.input_controls.len(), 3);
    assert!(probe.input_controls.iter().all(|(_, enabled)| !enabled));
    assert!(!probe.documents[0].1); // Announcements begin paused, output remains readable.
    assert!(probe.documents[0].2);
    assert_eq!(probe.toggles[0].0, Some(false));
    assert!(probe.toggles[0].1);
    for bounds in probe
        .documents
        .iter()
        .map(|v| v.3)
        .chain(probe.editors.iter().map(|v| v.3))
        .chain(probe.toggles.iter().map(|v| v.2))
        .chain(probe.sends.iter().map(|v| v.1))
    {
        assert!(
            bounds.x >= 0.0
                && bounds.y >= 0.0
                && bounds.x + bounds.width <= 520.1
                && bounds.y + bounds.height <= 480.1
        );
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
    }
}
#[test]
fn actual_pty_view_hides_concealed_cells_without_inventing_password_echo() {
    let mut state = ssh::render_fixture(ssh::RenderFixture::PtyOutput);
    state.terminal.clear();
    state.terminal.feed(b"public\x1b[8mnot-for-output\x1b[0m");
    let probe = inspect(&state, &mut renderer(), &access());
    assert!(probe.editors.is_empty());
    let value: String = probe.documents[0]
        .0
        .lines
        .iter()
        .flat_map(|line| &line.cells)
        .map(|cell| cell.text.as_str())
        .collect();
    assert!(value.contains("public"));
    assert!(!value.contains("not-for-output"));
    assert!(!probe.documents[0].1);
    // No input/password classification is inferred: only the actual rendered HIDDEN flag is honored.
}
#[test]
fn ordinary_local_privacy_toggle_changes_only_announcement_state_and_invalidates_scope() {
    let mut state = ssh::render_fixture(ssh::RenderFixture::PtyOutput);
    let scope = ssh::ssh_access::scope(&state);
    let before = ssh::terminal_access::viewport(&state.terminal);
    drop(ssh::update(
        &mut state,
        ssh::Message::SetAnnouncements(scope, false),
    ));
    assert!(!state.announcements_paused);
    assert_eq!(state.announcement_revision, scope.privacy_revision + 1);
    assert!(ssh::terminal_access::viewport(&state.terminal) == before);
    drop(ssh::update(
        &mut state,
        ssh::Message::SetAnnouncements(scope, true),
    ));
    assert!(!state.announcements_paused); // Old toggle event cannot apply after its own scope changed.
    let probe = inspect(&state, &mut renderer(), &access());
    assert!(probe.documents[0].1);
}

#[test]
fn minimum_window_long_notice_and_pty_footers_keep_toggle_and_escape_reachable() {
    let mut renderer = renderer();
    for kind in [
        ssh::RenderFixture::LegacyOutputError,
        ssh::RenderFixture::PtyOutput,
    ] {
        let state = ssh::render_fixture(kind);
        let probe = inspect(&state, &mut renderer, &access());
        assert!(probe.documents[0].3.height > 0.0);
        for key in ["ssh-output-announcements", "ssh-back"] {
            let id = Id::from(ssh::scoped_id(&state, key));
            let (_, bounds) = probe
                .focusable_bounds
                .iter()
                .find(|(candidate, _)| *candidate == id)
                .expect("ordinary footer focus target");
            assert!(bounds.width > 0.0 && bounds.height > 0.0);
            assert!(
                bounds.x >= 0.0
                    && bounds.y >= 0.0
                    && bounds.x + bounds.width <= 520.1
                    && bounds.y + bounds.height <= 480.1
            );
        }
    }
}
