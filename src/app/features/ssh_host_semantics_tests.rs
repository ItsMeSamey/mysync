//! Focused ordinary reducer/widget checks; private, not executed.
use super::*;
use iced::advanced::widget::operation::Operation;
use iced::{Rectangle, Renderer, Size};
use iced_winit::accessibility::{SemanticField, SemanticGroup, SemanticRoleControl, SemanticText};
use std::any::Any;

fn ready() -> State {
    super::super::tests::ready()
}
fn request(state: &State, message: Message) -> SemanticTarget {
    control_target_with_capability(state, &message, true).unwrap()
}

#[test]
fn host_confirmation_requires_request_and_rejects_cancel_reopen_aba() {
    let mut state = ready();
    let context = state.context.clone().unwrap();
    let directory = state.directory.as_ref().unwrap();
    let confirmation = Confirmation::Remove(directory.services[0].clone(), directory.owner.clone());
    assert!(
        control_target(
            &state,
            &Message::Confirm(context.clone(), confirmation.clone())
        )
        .is_none()
    );
    let begin = request(
        &state,
        Message::RequestConfirmation(context.clone(), confirmation.clone()),
    );
    let message = resolve_with_capability(&state, begin, true).unwrap();
    drop(update_with_capability(&mut state, message, true));
    let confirm = request(
        &state,
        Message::Confirm(context.clone(), confirmation.clone()),
    );
    assert!(matches!(
        resolve_with_capability(&state, confirm.clone(), true),
        Some(Message::Confirm(..))
    ));
    drop(update_with_capability(
        &mut state,
        Message::CancelConfirmation(context.clone(), confirmation.clone()),
        true,
    ));
    drop(update_with_capability(
        &mut state,
        Message::RequestConfirmation(context, confirmation),
        true,
    ));
    assert!(resolve_with_capability(&state, confirm, true).is_none());
}

#[test]
fn host_name_uses_real_optional_validator_and_current_draft() {
    let mut state = ready();
    let context = state.context.clone().unwrap();
    drop(update_with_capability(
        &mut state,
        Message::NewShell(context.clone()),
        true,
    ));
    let name = semantic_field_target(&state).unwrap();
    assert!(!name.required());
    assert_eq!(semantic_field_value(&state, &name), Some(""));
    let message = semantic_field_resolve(&state, name.clone(), "\u{e9}".repeat(129)).unwrap();
    drop(update_with_capability(&mut state, message, true));
    assert!(semantic_field_resolve(&state, name, "stale".into()).is_none());
    let draft = state.draft.clone().unwrap();
    let create = request(&state, Message::CreateAndStart(context, draft));
    let message = resolve_with_capability(&state, create, true).unwrap();
    drop(update_with_capability(&mut state, message, true));
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|error| error.contains("256"))
    );
    assert!(state.pending.is_none() && state.active.is_none());
}

#[test]
fn host_group_deselection_and_capability_are_current_state_gates() {
    let mut state = ready();
    let context = state.context.clone().unwrap();
    let new = request(&state, Message::NewShell(context.clone()));
    assert!(resolve_with_capability(&state, new, false).is_none());
    drop(update_with_capability(
        &mut state,
        Message::NewShell(context.clone()),
        true,
    ));
    let draft = state.draft.as_mut().unwrap();
    draft.group_ids.insert("unavailable".into());
    let id = draft.id.clone();
    let remove = request(
        &state,
        Message::ToggleGroup(context.clone(), id.clone(), "unavailable".into(), false),
    );
    let message = resolve_with_capability(&state, remove, true).unwrap();
    drop(update_with_capability(&mut state, message, true));
    assert!(
        control_target(
            &state,
            &Message::ToggleGroup(context, id, "unavailable".into(), true)
        )
        .is_none()
    );
}

#[test]
fn host_noop_and_endpoint_replacement_preserve_then_revoke_scope() {
    let mut state = ready();
    let context = state.context.clone().unwrap();
    let refresh = request(&state, Message::Refresh(context.clone()));
    let revision = semantic_revision(&state);
    drop(update_with_capability(
        &mut state,
        Message::HostEnded(999, Ok(())),
        true,
    ));
    assert_eq!(revision, semantic_revision(&state));
    let mut replacement = context;
    replacement.endpoint.token = "replacement-only-test".into();
    // Drop the ordinary loading task; no socket/runtime starts in this test.
    drop(set_context(&mut state, Some(replacement)));
    assert!(semantic_revision(&state) > revision);
    assert!(resolve_with_capability(&state, refresh, true).is_none());
}

#[derive(Default)]
struct Probe {
    controls: Vec<(String, bool, ControlRole)>,
    fields: Vec<(String, bool, bool)>,
    groups: Vec<String>,
    status: Vec<(String, bool)>,
}
impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn Any) {
        if let Some(node) = value.downcast_ref::<SemanticRoleControl>() {
            self.controls
                .push((node.control.label.clone(), node.control.enabled, node.role));
        }
        if let Some(node) = value.downcast_ref::<SemanticField>() {
            self.fields
                .push((node.label.clone(), node.required, node.invalid));
        }
        if let Some(node) = value.downcast_ref::<SemanticGroup>() {
            self.groups.push(node.label.clone());
        }
        if let Some(node) = value.downcast_ref::<SemanticText>() {
            self.status.push((node.value.clone(), node.announce));
        }
    }
}
fn inspect(
    state: &State,
    owner: Option<&Accessibility>,
    size: Size,
    renderer: &mut Renderer,
) -> Probe {
    let mut ui = iced_runtime::UserInterface::build(
        view_with_controls(state, owner),
        size,
        iced_runtime::user_interface::Cache::default(),
        renderer,
    );
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    probe
}
#[test]
fn actual_host_widgets_expose_optional_name_and_preserve_ordinary_only_wrapper() {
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
    let owner = Accessibility::new();
    let mut state = ready();
    let context = state.context.clone().unwrap();
    let ordinary = inspect(&state, None, Size::new(900.0, 800.0), &mut renderer);
    assert!(ordinary.controls.is_empty() && ordinary.fields.is_empty());
    let listing = inspect(&state, Some(&owner), Size::new(900.0, 800.0), &mut renderer);
    assert!(
        listing
            .controls
            .iter()
            .any(|(label, _, role)| label == "Start" && *role == ControlRole::Button)
    );
    assert!(listing.groups.iter().any(|label| label == "Saved shell"));
    drop(update_with_capability(
        &mut state,
        Message::NewShell(context),
        true,
    ));
    for size in [Size::new(520.0, 480.0), Size::new(900.0, 800.0)] {
        let draft = inspect(&state, Some(&owner), size, &mut renderer);
        assert!(
            draft
                .fields
                .iter()
                .any(|(label, required, invalid)| label == "Name (optional)"
                    && !*required
                    && !*invalid)
        );
        assert!(
            draft
                .controls
                .iter()
                .any(|(label, _, _)| label == "Create and start")
        );
        assert!(draft.controls.iter().any(|(label, _, _)| label == "Cancel"));
        assert!(
            !draft
                .controls
                .iter()
                .any(|(label, _, _)| label == "Start" || label == "Remove")
        );
    }
}
