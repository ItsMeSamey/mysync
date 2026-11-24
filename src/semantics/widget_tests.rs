//! Private host tests attached beneath the actual Refresh semantics module.
//! No native permits are fabricated across the crate boundary.
#![forbid(unsafe_code)]

use super::*;
use std::any::Any;

#[derive(Clone)]
struct Metadata {
    identity: OpaqueId,
    occurrence: OpaqueId,
    label: String,
    enabled: bool,
    focused: bool,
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
                focused: control.focused,
                has_activation: control.activate.is_some(),
            });
        }
    }
}

fn renderer() -> Renderer {
    // Same existing CPU-widget renderer API used by ui.rs regressions.
    futures::executor::block_on(<Renderer as iced::advanced::renderer::Headless>::new(
        iced::Font::default(),
        16.0.into(),
        Some("tiny-skia"),
    ))
    .expect("existing CPU renderer supports widget regressions")
}

fn wrapped(owner: &RefreshAccessibility, enabled: bool) -> Element<'static, ()> {
    let id = Id::new("refresh-widget-test");
    let action = enabled.then_some(());
    let inner = super::super::keyboard::keyboard_control_with_temporary_disable(
        id.clone(),
        action,
        false,
        iced::widget::button("synthetic unopted inner text").on_press_maybe(action),
    );
    refresh_control(owner, id, enabled, inner)
}

fn inspect(
    owner: &RefreshAccessibility,
    enabled: bool,
    cache: iced_runtime::user_interface::Cache,
    renderer: &mut Renderer,
    focus: bool,
) -> (Metadata, iced_runtime::user_interface::Cache) {
    let mut ui = iced_runtime::UserInterface::build(
        wrapped(owner, enabled),
        Size::new(520.0, 480.0),
        cache,
        renderer,
    );
    if focus {
        ui.operate(
            renderer,
            &mut iced::advanced::widget::operation::focusable::focus::<()>(Id::new(
                "refresh-widget-test",
            )),
        );
    }
    let mut probe = Probe::default();
    ui.operate(renderer, &mut probe);
    assert_eq!(probe.0.len(), 1);
    (probe.0.remove(0), ui.into_cache())
}

#[test]
fn actual_wrapper_exports_literal_refresh_instead_of_inner_text_and_tracks_focus() {
    let owner = RefreshAccessibility::new();
    let mut renderer = renderer();
    let (before, cache) = inspect(&owner, true, Default::default(), &mut renderer, false);
    let (focused, _) = inspect(&owner, true, cache, &mut renderer, true);

    assert_eq!(before.label, "Refresh");
    assert_eq!(focused.label, "Refresh");
    assert!(before.enabled && before.has_activation);
    assert!(!before.focused);
    assert!(focused.focused);
    assert_eq!(focused.identity, before.identity);
    assert_eq!(focused.occurrence, before.occurrence);
}

#[test]
fn disabled_wrapper_removes_activation_and_reenable_rotates_the_occurrence() {
    let owner = RefreshAccessibility::new();
    let mut renderer = renderer();
    let (enabled, cache) = inspect(&owner, true, Default::default(), &mut renderer, false);
    let (disabled, cache) = inspect(&owner, false, cache, &mut renderer, false);
    let (again, _) = inspect(&owner, true, cache, &mut renderer, false);

    assert_eq!(disabled.label, "Refresh");
    assert!(!disabled.enabled && !disabled.has_activation);
    assert!(again.enabled && again.has_activation);
    assert_eq!(again.identity, enabled.identity);
    assert_ne!(disabled.occurrence, enabled.occurrence);
    assert_ne!(again.occurrence, disabled.occurrence);
    assert_ne!(again.occurrence, enabled.occurrence);
}

#[test]
fn cached_widget_cannot_reuse_a_replaced_app_owners_identity() {
    let owner = RefreshAccessibility::new();
    let mut renderer = renderer();
    let (before, cache) = inspect(&owner, true, Default::default(), &mut renderer, false);
    drop(owner);
    let next_owner = RefreshAccessibility::new();
    let (after, _) = inspect(&next_owner, true, cache, &mut renderer, false);

    assert_ne!(after.identity, before.identity);
    assert_ne!(after.occurrence, before.occurrence);
}

fn source(owner: &RefreshAccessibility) -> StreamIdentity {
    StreamIdentity {
        identity: owner.identity,
        broker: Arc::downgrade(&owner.broker),
    }
}

#[test]
fn dropping_an_old_subscription_preserves_the_successor_registration() {
    let owner = RefreshAccessibility::new();
    let source = source(&owner);
    let mut old = request_stream(&source);
    assert!(matches!(
        old.receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty),
    ));
    let mut current = request_stream(&source);
    assert!(matches!(
        old.receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected),
    ));

    drop(old);

    assert!(
        matches!(
            current.receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
        ),
        "an old subscription must not unregister the live publisher"
    );
    drop(current);
    assert!(
        owner
            .broker
            .current
            .lock()
            .expect("unpoisoned fixture")
            .is_none(),
        "the exact current subscription unregisters itself",
    );
}

#[test]
fn subscription_and_publisher_do_not_keep_the_app_owner_alive() {
    let owner = RefreshAccessibility::new();
    let source = source(&owner);
    let mut stream = request_stream(&source);
    let publisher = Publisher {
        broker: source.broker.clone(),
        epoch: owner.epoch,
    };

    drop(owner);

    assert!(source.broker.upgrade().is_none());
    assert!(publisher.broker.upgrade().is_none());
    assert!(matches!(
        stream.receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected),
    ));
}

#[test]
fn late_subscription_after_owner_drop_is_closed_without_registration() {
    let owner = RefreshAccessibility::new();
    let source = source(&owner);
    drop(owner);

    let mut late = request_stream(&source);

    assert!(matches!(
        late.receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected),
    ));
}
