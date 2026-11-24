//! Private host checks of the real UI reducer/view integration.
//! Returned effects are dropped, never polled or submitted to an executor.
#![forbid(unsafe_code)]

use super::*;
use iced::advanced::widget::{Id, Operation};
use iced_winit::accessibility::{OpaqueId, SemanticControl};
use std::any::Any;

#[derive(Clone)]
struct Metadata {
    identity: OpaqueId,
    occurrence: OpaqueId,
    label: String,
    enabled: bool,
    has_activation: bool,
}

#[derive(Default)]
struct Probe(Vec<Metadata>);

impl Operation for Probe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(control) = state.downcast_mut::<SemanticControl>() {
            self.0.push(Metadata {
                identity: control.identity,
                occurrence: control.occurrence,
                label: control.label.clone(),
                enabled: control.enabled,
                has_activation: control.activate.is_some(),
            });
        }
    }
}

fn renderer() -> iced::Renderer {
    futures::executor::block_on(<iced::Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    ))
    .expect("existing CPU renderer supports widget regressions")
}

fn ready() -> State {
    let (mut state, initial_effect) = boot();
    drop(initial_effect);
    state.busy = false;
    state.initial_loading = false;
    state.width = 520.0;
    state
}

fn collect(
    state: &State,
    cache: iced_runtime::user_interface::Cache,
    renderer: &mut iced::Renderer,
) -> (Vec<Metadata>, iced_runtime::user_interface::Cache) {
    let mut ui =
        iced_runtime::UserInterface::build(view(state), Size::new(520.0, 480.0), cache, renderer);
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    (probe.0, ui.into_cache())
}

#[test]
fn normal_refresh_completion_before_another_view_rotates_the_old_occurrence() {
    let mut state = ready();
    let mut renderer = renderer();
    let (before, cache) = collect(&state, Default::default(), &mut renderer);
    assert_eq!(before.len(), 1);
    assert!(before[0].enabled);

    // Ordinary reducer transitions are real; the network effect is never run.
    let refresh = update_with_effects(
        &mut state,
        Message::Refresh,
        |_, _| panic!("Refresh must not request a terminal"),
        || panic!("Refresh must not request shutdown"),
    );
    assert!(state.busy && state.refreshing);
    drop(refresh);
    let completion = update_with_effects(
        &mut state,
        Message::Loaded(Err("synthetic unavailable result".into())),
        |_, _| panic!("Load completion must not request a terminal"),
        || panic!("Load completion must not request shutdown"),
    );
    drop(completion);
    assert!(!state.busy && !state.refreshing);
    // No disabled view was built between these two reducer messages.
    let (after, _) = collect(&state, cache, &mut renderer);

    assert_eq!(after.len(), 1);
    assert_eq!(after[0].identity, before[0].identity);
    assert_ne!(after[0].occurrence, before[0].occurrence);
    assert!(after[0].enabled && after[0].has_activation);
}

#[test]
fn actual_ui_exports_only_refresh_and_preserves_occurrence_for_appearance_changes() {
    let mut state = ready();
    // Artificial fixture text must remain outside the explicit semantic wrapper.
    state.name = "synthetic unopted name".to_owned();
    state.error = Some("synthetic unopted error".to_owned());
    state.notice = Some("synthetic unopted notice".to_owned());
    let mut renderer = renderer();
    let (before, cache) = collect(&state, Default::default(), &mut renderer);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].label, "Refresh");

    let changed = update_with_effects(
        &mut state,
        Message::Appearance(false, Color::from_rgb(0.2, 0.4, 0.6)),
        |_, _| panic!("Appearance must not request a terminal"),
        || panic!("Appearance must not request shutdown"),
    );
    drop(changed);
    let (after, _) = collect(&state, cache, &mut renderer);

    assert_eq!(after.len(), 1);
    assert_eq!(after[0].label, "Refresh");
    assert_eq!(after[0].identity, before[0].identity);
    assert_eq!(after[0].occurrence, before[0].occurrence);
}

#[test]
fn actual_cleanup_replacement_views_do_not_export_hidden_refresh() {
    let mut state = ready();
    let mut renderer = renderer();
    let (ordinary, cache) = collect(&state, Default::default(), &mut renderer);
    assert_eq!(ordinary.len(), 1);

    state.shutdown_failed = Some("synthetic cleanup failure".to_owned());
    let (failed, cache) = collect(&state, cache, &mut renderer);
    assert!(failed.is_empty());

    state.shutdown_failed = None;
    state.shutdown_pending = Some("synthetic cleanup pending".to_owned());
    let (pending, _) = collect(&state, cache, &mut renderer);
    assert!(pending.is_empty());
}
