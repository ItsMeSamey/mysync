// Included in existing private accessibility::action_tests. Prepared, unrun.
// Uses real stock Iced widgets, CPU renderer, Protocol leases and production Walk
// operations. No native Adapter/window/service or public permit constructor.
use crate::core::widget::{Tree, tree};
use crate::core::{Clipboard, layout, mouse, renderer};
use crate::core::{Element, Event, Font, Layout, Length, Shell, Size, Theme, Widget};
use iced_widget::{Space, button, column, scrollable, text_input};

type ScrollRenderer = iced_tiny_skia::Renderer;
type ScrollElement<'a> = Element<'a, ScrollWidgetMessage, Theme, ScrollRenderer>;
type ScrollEditor = text_input::State<<ScrollRenderer as crate::core::text::Renderer>::Paragraph>;
#[derive(Clone, Debug)]
enum ScrollWidgetMessage {
    Click,
    Edit,
}
#[derive(Clone, Copy)]
enum ScrollMarker {
    None,
    Field,
    Control,
}
#[derive(Clone, Copy)]
struct ScrollKeys {
    field: (OpaqueId, OpaqueId),
    control: (OpaqueId, OpaqueId),
}
struct ScrollAnnotation<'a> {
    content: ScrollElement<'a>,
    marker: ScrollMarker,
    key: (OpaqueId, OpaqueId),
    covered: bool,
    edits: Arc<std::sync::atomic::AtomicUsize>,
    clicks: Arc<std::sync::atomic::AtomicUsize>,
}
impl Widget<ScrollWidgetMessage, Theme, ScrollRenderer> for ScrollAnnotation<'_> {
    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }
    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }
    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }
    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &ScrollRenderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &ScrollRenderer,
        operation: &mut dyn Operation,
    ) {
        if self.covered {
            // Explicit fixture for the application's inert operation contract:
            // retain its real layout but expose neither markers nor descendants.
            self.content.as_widget_mut().operate(
                tree,
                layout,
                renderer,
                &mut operation::focusable::unfocus::<()>(),
            );
            return;
        }
        match self.marker {
            ScrollMarker::None => {}
            ScrollMarker::Field => {
                let editor = tree.state.downcast_ref::<ScrollEditor>();
                let value = text_input::Value::new("public value");
                let selection = match editor.cursor().state(&value) {
                    text_input::cursor::State::Index(index) => FieldSelection {
                        anchor: index,
                        focus: index,
                    },
                    text_input::cursor::State::Selection { start, end } => FieldSelection {
                        anchor: start,
                        focus: end,
                    },
                };
                let edits = self.edits.clone();
                let mut marker = SemanticField {
                    identity: self.key.0,
                    occurrence: self.key.1,
                    label: "Nested public field".into(),
                    enabled: true,
                    read_only: false,
                    required: false,
                    invalid: false,
                    focused: editor.is_focused(),
                    value: FieldValue::Text {
                        value: "public value".into(),
                        character_lengths: Some(vec![1; 12]),
                    },
                    selection: Some(selection),
                    edit: Some(Box::new(move |_, permit| {
                        if !permit.consume() {
                            return false;
                        }
                        let _ = edits.fetch_add(1, Ordering::Relaxed);
                        true
                    })),
                };
                operation.custom(
                    Some(&Id::new("nested-public-field")),
                    layout.bounds(),
                    &mut marker,
                );
            }
            ScrollMarker::Control => {
                let clicks = self.clicks.clone();
                let mut marker = SemanticControl {
                    identity: self.key.0,
                    occurrence: self.key.1,
                    label: "Nested apply".into(),
                    enabled: true,
                    focused: false,
                    activate: Some(Box::new(move |permit| {
                        if !permit.consume() {
                            return false;
                        }
                        let _ = clicks.fetch_add(1, Ordering::Relaxed);
                        true
                    })),
                };
                operation.custom(Some(&Id::new("nested-apply")), layout.bounds(), &mut marker);
            }
        }
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &ScrollRenderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, ScrollWidgetMessage>,
        viewport: &Rectangle,
    ) {
        if !self.covered {
            self.content.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut ScrollRenderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
}
fn nested_scroll_form(
    keys: ScrollKeys,
    covered: bool,
    edits: Arc<std::sync::atomic::AtomicUsize>,
    clicks: Arc<std::sync::atomic::AtomicUsize>,
) -> ScrollElement<'static> {
    let field = Element::new(ScrollAnnotation {
        content: text_input("not the value", "public value")
            .id("nested-public-field")
            .on_input(|_| ScrollWidgetMessage::Edit)
            .line_height(crate::core::text::LineHeight::Absolute(24.0.into()))
            .padding(8)
            .into(),
        marker: ScrollMarker::Field,
        key: keys.field,
        covered: false,
        edits: edits.clone(),
        clicks: clicks.clone(),
    });
    let apply = Element::new(ScrollAnnotation {
        content: button("Apply")
            .on_press(ScrollWidgetMessage::Click)
            .height(40)
            .into(),
        marker: ScrollMarker::Control,
        key: keys.control,
        covered: false,
        edits: edits.clone(),
        clicks: clicks.clone(),
    });
    // Default vertical Scrollbars are start-anchored, matching the supported
    // production reveal contract. Both scrollables use the real stock State.
    let inner = scrollable(
        column![
            Space::new().height(450),
            field,
            apply,
            Space::new().height(80)
        ]
        .spacing(8),
    )
    .id("inner-form-scroll")
    .height(160)
    .width(Length::Fill);
    let outer =
        scrollable(column![Space::new().height(180), inner, Space::new().height(300)].spacing(8))
            .id("outer-form-scroll")
            .height(Length::Fill)
            .width(Length::Fill);
    Element::new(ScrollAnnotation {
        content: outer.into(),
        marker: ScrollMarker::None,
        key: keys.field,
        covered,
        edits,
        clicks,
    })
}
#[derive(Default)]
struct ScrollStateProbe {
    translations: Vec<Vector>,
}
impl Operation for ScrollStateProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.translations.push(translation);
    }
}
fn real_scroll_walk(
    ui: &mut UserInterface<'_, ScrollWidgetMessage, Theme, ScrollRenderer>,
    renderer: &ScrollRenderer,
    dispatch: Option<Dispatch>,
) -> Walk {
    let mut walk = Walk::new(Rectangle::with_size(Size::new(320.0, 220.0)));
    walk.dispatch = dispatch;
    ui.operate(renderer, &mut walk);
    walk
}
fn current_widget_dispatch(
    description: &Description,
    action: Action,
    protocol: &Protocol,
    records: &HashMap<(OpaqueId, OpaqueId), Record>,
) -> Dispatch {
    let record = &records[&description.key];
    Dispatch {
        description: description.clone(),
        action,
        data: None,
        text_node: record.text_id,
        document_ids: record.document_ids.clone(),
        permit: protocol.permit(record),
    }
}

#[test]
fn actual_nested_scrollables_reveal_current_nodes_without_edit_activation_or_focus() {
    let mut renderer = ScrollRenderer::new(Font::default(), 16.0.into());
    let keys = ScrollKeys {
        field: (OpaqueId::new(), OpaqueId::new()),
        control: (OpaqueId::new(), OpaqueId::new()),
    };
    let edits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let clicks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut ui = UserInterface::build(
        nested_scroll_form(keys, false, edits.clone(), clicks.clone()),
        Size::new(320.0, 220.0),
        crate::runtime::user_interface::Cache::default(),
        &mut renderer,
    );
    let protocol = Protocol::new();
    let initial = real_scroll_walk(&mut ui, &renderer, None);
    let field = initial
        .descriptions
        .iter()
        .find(|item| item.key == keys.field)
        .unwrap()
        .clone();
    let control = initial
        .descriptions
        .iter()
        .find(|item| item.key == keys.control)
        .unwrap()
        .clone();
    assert!(!field.visible && !control.visible && field.reveal.len() == 2);
    let mut records = HashMap::new();
    reconcile_records(&mut records, &initial.descriptions);
    let field_id = records[&keys.field].id;
    let control_id = records[&keys.control].id;
    let (mut node, _) = semantic_nodes(&field, records[&keys.field].text_id);
    add_reveal_action(&mut node, &field);
    assert!(node.supports_action(Action::ScrollIntoView));
    let (mut node, _) = semantic_nodes(&control, records[&keys.control].text_id);
    add_reveal_action(&mut node, &control);
    assert!(!node.supports_action(Action::Click));
    let mut before = ScrollStateProbe::default();
    ui.operate(&renderer, &mut before);
    assert_eq!(before.translations.len(), 2);
    assert!(before.translations.iter().all(|offset| offset.y == 0.0));
    let rejected = current_widget_dispatch(&control, Action::Click, &protocol, &records);
    let unused = rejected.permit.clone();
    let rejected = real_scroll_walk(&mut ui, &renderer, Some(rejected));
    assert!(!rejected.invoked && rejected.focus.is_none() && rejected.reveal.is_none());
    assert!(
        unused.consume(),
        "offscreen Click did not consume admission"
    );
    let reveal = real_scroll_walk(
        &mut ui,
        &renderer,
        Some(current_widget_dispatch(
            &field,
            Action::ScrollIntoView,
            &protocol,
            &records,
        )),
    );
    assert!(!reveal.invoked && reveal.focus.is_none());
    let (moves, permit) = reveal.reveal.expect("current production Walk reveal plan");
    assert_eq!(moves.len(), 2);
    assert!(
        permit.consume(),
        "same final once-only gate used by WindowBridge::dispatch"
    );
    ui.operate(&renderer, &mut RevealScroll { moves, index: 0 });
    let shown = real_scroll_walk(&mut ui, &renderer, None);
    let field = shown
        .descriptions
        .iter()
        .find(|item| item.key == keys.field)
        .unwrap()
        .clone();
    assert!(field.visible && !field.focused);
    assert!(field.bounds.y >= -0.5 && field.bounds.y + field.bounds.height <= 220.5);
    let mut after = ScrollStateProbe::default();
    ui.operate(&renderer, &mut after);
    assert_eq!(after.translations.len(), 2);
    assert!(after.translations.iter().all(|offset| offset.y > 0.0));
    assert_eq!(edits.load(Ordering::Relaxed), 0);
    assert_eq!(clicks.load(Ordering::Relaxed), 0);
    assert!(
        matches!(&field.kind,SemanticKind::Field{value:FieldValue::Text{value,..},..}if value=="public value")
    );
    reconcile_records(&mut records, &shown.descriptions);
    assert_eq!(records[&keys.field].id, field_id);
    assert_eq!(records[&keys.control].id, control_id);
    // Focus uses the actual stock editor's Focusable state and the existing
    // final production permit gate, after the reveal-only assertions above.
    let focus = real_scroll_walk(
        &mut ui,
        &renderer,
        Some(current_widget_dispatch(
            &field,
            Action::Focus,
            &protocol,
            &records,
        )),
    );
    let (id, permit) = focus.focus.expect("current enabled field");
    assert!(apply_current_focus(id, permit, |id| {
        ui.operate(
            &renderer,
            &mut RevealScroll {
                moves: focus.focus_moves,
                index: 0,
            },
        );
        ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
    }));
    let focused = real_scroll_walk(&mut ui, &renderer, None);
    assert!(
        focused
            .descriptions
            .iter()
            .any(|item| item.key == keys.field && item.focused)
    );
    assert_eq!(edits.load(Ordering::Relaxed), 0);
    assert_eq!(clicks.load(Ordering::Relaxed), 0);
    reconcile_records(&mut records, &focused.descriptions);
    let control = focused
        .descriptions
        .iter()
        .find(|item| item.key == keys.control)
        .unwrap()
        .clone();
    let reveal = real_scroll_walk(
        &mut ui,
        &renderer,
        Some(current_widget_dispatch(
            &control,
            Action::ScrollIntoView,
            &protocol,
            &records,
        )),
    );
    assert!(!reveal.invoked && reveal.focus.is_none());
    if let Some((moves, permit)) = reveal.reveal {
        assert!(permit.consume());
        ui.operate(&renderer, &mut RevealScroll { moves, index: 0 });
    }
    let ready = real_scroll_walk(&mut ui, &renderer, None);
    assert!(
        ready
            .descriptions
            .iter()
            .any(|item| item.key == keys.field && item.focused)
    );
    assert_eq!(clicks.load(Ordering::Relaxed), 0);
    assert_eq!(edits.load(Ordering::Relaxed), 0);
    let control = ready
        .descriptions
        .iter()
        .find(|item| item.key == keys.control)
        .unwrap()
        .clone();
    assert!(control.visible);
    reconcile_records(&mut records, &ready.descriptions);
    let clicked = real_scroll_walk(
        &mut ui,
        &renderer,
        Some(current_widget_dispatch(
            &control,
            Action::Click,
            &protocol,
            &records,
        )),
    );
    assert!(clicked.invoked);
    assert_eq!(clicks.load(Ordering::Relaxed), 1);
    assert_eq!(edits.load(Ordering::Relaxed), 0);
    // Reuse the actual widget cache while an inert covering scope removes this
    // subtree from semantic traversal. The old current record lease is retired.
    let old = protocol.permit(&records[&keys.field]);
    let cache = ui.into_cache();
    let mut covered = UserInterface::build(
        nested_scroll_form(keys, true, edits.clone(), clicks.clone()),
        Size::new(320.0, 220.0),
        cache,
        &mut renderer,
    );
    let hidden = real_scroll_walk(&mut covered, &renderer, None);
    assert!(hidden.descriptions.is_empty());
    reconcile_records(&mut records, &hidden.descriptions);
    assert!(records.is_empty());
    assert!(!old.consume());
    assert_eq!(clicks.load(Ordering::Relaxed), 1);
    assert_eq!(edits.load(Ordering::Relaxed), 0);
}
