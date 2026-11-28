//! Keyboard support for Iced 0.14 controls; keep this module identical in all apps.
//!
//! Wrap a stock button or checkbox whose own enabled/action state matches
//! on_activate. Do not wrap a text input or a composite containing focusable
//! children. Give each control a stable semantic ID, including dynamic rows.

use std::cell::Cell;

use iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use iced::advanced::widget::operation::{self, Focusable, Operation, Outcome};
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{
    Border, Color, Element, Event, Length, Rectangle, Renderer, Size, Task, Theme, Vector,
    keyboard, touch, window,
};

pub fn keyboard_control<'a, Message: Clone + 'a>(
    id: impl Into<Id>,
    on_activate: Option<Message>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    keyboard_control_with_temporary_disable(id, on_activate, false, content)
}

/// Preserve only existing focus across a temporary background read. The action
/// and stock control remain disabled. Unfocused disabled controls stay skipped;
/// Tab, explicit focus and pointer input can still move focus away permanently.
pub fn keyboard_control_with_temporary_disable<'a, Message: Clone + 'a>(
    id: impl Into<Id>,
    on_activate: Option<Message>,
    temporarily_disabled: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(KeyboardControl {
        id: id.into(),
        on_activate,
        temporarily_disabled,
        content: content.into(),
    })
}

struct KeyboardControl<'a, Message, R = Renderer> {
    id: Id,
    on_activate: Option<Message>,
    temporarily_disabled: bool,
    content: Element<'a, Message, Theme, R>,
}

impl<Message: Clone, R: renderer::Renderer> KeyboardControl<'_, Message, R> {
    fn reconcile(&self, tree: &mut Tree) {
        let reset_pressed_content = tree.state.downcast_mut::<FocusState>().reconcile(
            &self.id,
            self.on_activate.is_some(),
            self.temporarily_disabled,
        );
        if reset_pressed_content {
            // A stock button retains its pressed state while disabled. Drop that
            // pending press so a later release cannot activate after reenabling.
            tree.children[0] = Tree::new(&self.content);
        }
    }
}

#[derive(Debug)]
struct FocusState {
    id: Id,
    focused: bool,
    window_focused: bool,
    enabled: bool,
    inert_paint_depth: Cell<usize>,
}

impl FocusState {
    fn new(id: Id) -> Self {
        Self {
            id,
            focused: false,
            window_focused: true,
            enabled: false,
            inert_paint_depth: Cell::new(0),
        }
    }

    fn reconcile(&mut self, id: &Id, enabled: bool, temporarily_disabled: bool) -> bool {
        let reset_pressed_content = (self.enabled && !enabled) || self.id != *id;
        self.enabled = enabled;
        if self.id != *id {
            self.id = id.clone();
            self.focused = false;
        }
        if !enabled && !temporarily_disabled {
            self.focused = false;
        }
        reset_pressed_content
    }
}

impl Focusable for FocusState {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl<Message: Clone, R: renderer::Renderer> Widget<Message, Theme, R>
    for KeyboardControl<'_, Message, R>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FocusState>()
    }

    fn state(&self) -> tree::State {
        let mut state = FocusState::new(self.id.clone());
        state.enabled = self.on_activate.is_some();
        tree::State::new(state)
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        self.reconcile(tree);
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &R, limits: &layout::Limits) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &R,
        operation: &mut dyn Operation,
    ) {
        self.reconcile(tree);
        let state = tree.state.downcast_mut::<FocusState>();
        if self.on_activate.is_some() || (self.temporarily_disabled && state.focused) {
            operation.focusable(Some(&self.id), layout.bounds(), state);
        }
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &R,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let previous = {
            let state = tree.state.downcast_ref::<FocusState>();
            (state.focused, state.window_focused)
        };
        self.reconcile(tree);
        let state = tree.state.downcast_mut::<FocusState>();

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                // Clear non-hit siblings even after the clicked widget captures.
                // Pointer activation itself remains the stock widget's job.
                state.focused = self.on_activate.is_some()
                    && !shell.is_event_captured()
                    && cursor.is_over(layout.bounds())
                    && cursor.is_over(*viewport);
            }
            Event::Window(window::Event::Focused) => state.window_focused = true,
            Event::Window(window::Event::Unfocused) => state.window_focused = false,
            _ => {}
        }

        if previous != (state.focused, state.window_focused) {
            shell.request_redraw();
        }

        if !shell.is_event_captured()
            && state.focused
            && state.window_focused
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            }) = event
            && matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
            )
            && !modifiers.intersects(
                keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::LOGO,
            )
        {
            // Consume repeats too, so a subscription cannot submit a second time.
            if !repeat && let Some(message) = self.on_activate.as_ref() {
                shell.publish(message.clone());
            }
            shell.capture_event();
            return;
        }

        if self.on_activate.is_none() && !matches!(event, Event::Window(_)) {
            return;
        }
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            // The stock button cancels either pointer's press on FingerLost.
            // Keep its laid-out content and forward the window event afterwards.
            let cancel = Event::Touch(touch::Event::FingerLost {
                id: touch::Finger(0),
                position: cursor.position().unwrap_or_default(),
            });
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                &cancel,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut R,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        let state = tree.state.downcast_ref::<FocusState>();
        if (self.on_activate.is_some() || self.temporarily_disabled)
            && state.focused
            && state.window_focused
            && state.inert_paint_depth.get() == 0
        {
            renderer.with_layer(*viewport, |renderer| {
                let palette = theme.extended_palette();
                // An arbitrary accent can match either one of these colors.
                // Adjacent light/dark bands preserve a visible focus boundary.
                for (width, color) in [
                    (3.0, palette.background.base.color),
                    (1.0, palette.background.base.text),
                ] {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: layout.bounds(),
                            border: Border {
                                color,
                                width,
                                radius: 4.0.into(),
                            },
                            ..renderer::Quad::default()
                        },
                        Color::TRANSPARENT,
                    );
                }
            });
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &R,
    ) -> mouse::Interaction {
        if self.on_activate.is_none() {
            return mouse::Interaction::None;
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &R,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, R>> {
        self.on_activate.as_ref()?;
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

/// Wrap the app root so Tab changes focus before the next batched event.
/// Scope is a mounted container ID, matching focus_cycle; None uses the root.
/// Controls that capture Tab keep their own handling.
pub fn navigation<'a, Message: 'a>(
    scope: Option<Id>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Navigation {
        scope,
        content: content.into(),
    })
}

struct Navigation<'a, Message> {
    scope: Option<Id>,
    content: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for Navigation<'_, Message> {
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

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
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
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        if !shell.is_event_captured()
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Tab),
                modifiers,
                ..
            }) = event
            && !modifiers.intersects(
                keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::LOGO,
            )
        {
            // The subscription runs after the entire native event batch. Reuse
            // the focus/reveal operation here so a following activation sees
            // the new control, then capture Tab to avoid a second focus move.
            let cycle = CountFocus::new(FocusTarget::Cycle {
                backwards: modifiers.shift(),
            });
            let mut operation: Box<dyn Operation> = if let Some(scope) = &self.scope {
                Box::new(operation::scope(scope.clone(), cycle))
            } else {
                Box::new(cycle)
            };
            loop {
                self.content
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation.as_mut());
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    Outcome::None | Outcome::Some(()) => break,
                }
            }
            shell.capture_event();
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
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

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

/// Cycle once with no unfocused stop at either edge. Scope identifies a
/// container ID, not a control ID. Disabled controls are skipped, except an
/// already-focused temporarily disabled control so traversal can leave it.
pub fn focus_cycle<Message: Send + 'static>(scope: Option<Id>, backwards: bool) -> Task<Message> {
    let operation = CountFocus::new(FocusTarget::Cycle { backwards });
    if let Some(id) = scope {
        iced::advanced::widget::operate(operation::scope(id, operation))
    } else {
        iced::advanced::widget::operate(operation)
    }
}

/// Focus an existing ID and reveal it in its containing form scrollables.
pub fn focus<Message: Send + 'static>(id: impl Into<Id>) -> Task<Message> {
    iced::advanced::widget::operate(CountFocus::new(FocusTarget::Id(id.into())))
}

/// Restore a generation-bound origin only if it is still rendered. A stale
/// cancellation must neither focus nor clear focus in a replacement screen.
// Keep the shared module identical; main Files and Connect recovery use this.
#[allow(dead_code)]
pub fn focus_if_present<Message: Send + 'static>(id: impl Into<Id>) -> Task<Message> {
    focus_if_present_in(None, id)
}

/// Limit restoration to the still-present account/Provider form when supplied.
pub fn focus_if_present_in<Message: Send + 'static>(
    scope: Option<Id>,
    id: impl Into<Id>,
) -> Task<Message> {
    let operation = CountFocus::new(FocusTarget::IdIfPresent(id.into()));
    if let Some(scope) = scope {
        iced::advanced::widget::operate(operation::scope(scope, operation))
    } else {
        iced::advanced::widget::operate(operation)
    }
}

/// Reveal the currently focused control without choosing a new one. Scope
/// identifies a container, so focus in another pane or form is left untouched.
// Keep the shared module identical; Sync currently uses this entry point.
#[allow(dead_code)]
pub fn reveal_focused<Message: Send + 'static>(scope: Option<Id>) -> Task<Message> {
    let operation = CountFocus::new(FocusTarget::Current);
    if let Some(id) = scope {
        iced::advanced::widget::operate(operation::scope(id, operation))
    } else {
        iced::advanced::widget::operate(operation)
    }
}

/// Page one named text region without moving focus or activating a control.
pub fn scroll_page<Message: Send + 'static>(id: impl Into<Id>, down: bool) -> Task<Message> {
    struct Page {
        id: Id,
        down: bool,
    }

    impl Operation for Page {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            content: Rectangle,
            _: Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                state.scroll_by(
                    AbsoluteOffset {
                        x: 0.0,
                        y: if self.down {
                            bounds.height
                        } else {
                            -bounds.height
                        },
                    },
                    bounds,
                    content,
                );
            }
        }
    }

    iced::advanced::widget::operate(Page {
        id: id.into(),
        down,
    })
    .discard()
}

enum FocusTarget {
    Cycle { backwards: bool },
    Id(Id),
    IdIfPresent(Id),
    Current,
}

// The three apps use ordinary start-anchored vertical form scrollables.
// Iced's operation API exposes translations, not axis/anchor configuration.
// Keep this contract explicit; reverse-anchored scrollables need a separate adapter.
#[derive(Clone)]
struct ScrollFrame {
    index: usize,
    bounds: Rectangle,
    content_bounds: Rectangle,
    translation: Vector,
}

struct FocusEntry {
    id: Option<Id>,
    bounds: Rectangle,
    ancestors: Vec<ScrollFrame>,
}

struct CountFocus {
    target: FocusTarget,
    focused: Option<usize>,
    entries: Vec<FocusEntry>,
    scroll_index: usize,
    pending_scroll: Option<ScrollFrame>,
    ancestors: Vec<ScrollFrame>,
}

impl CountFocus {
    fn new(target: FocusTarget) -> Self {
        Self {
            target,
            focused: None,
            entries: Vec::new(),
            scroll_index: 0,
            pending_scroll: None,
            ancestors: Vec::new(),
        }
    }
}

impl<Message: 'static> Operation<Message> for CountFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        let entering_scroll = self.pending_scroll.take();
        let entered = entering_scroll.is_some();
        if let Some(frame) = entering_scroll {
            self.ancestors.push(frame);
        }
        operate(self);
        if entered {
            self.ancestors.pop();
        }
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.pending_scroll = Some(ScrollFrame {
            index: self.scroll_index,
            bounds,
            content_bounds,
            translation,
        });
        self.scroll_index += 1;
    }

    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        if state.is_focused() {
            self.focused = Some(self.entries.len());
        }
        self.entries.push(FocusEntry {
            id: id.cloned(),
            bounds,
            ancestors: self.ancestors.clone(),
        });
    }

    fn finish(&self) -> Outcome<Message> {
        let total = self.entries.len();
        if total == 0 {
            return Outcome::None;
        }
        let target = match &self.target {
            FocusTarget::Current => {
                let Some(index) = self.focused else {
                    return Outcome::None;
                };
                index
            }
            FocusTarget::Id(id) | FocusTarget::IdIfPresent(id) => {
                let Some(index) = self
                    .entries
                    .iter()
                    .position(|entry| entry.id.as_ref() == Some(id))
                else {
                    return if matches!(self.target, FocusTarget::IdIfPresent(_)) {
                        Outcome::None
                    } else {
                        Outcome::Chain(Box::new(operation::focusable::unfocus::<Message>()))
                    };
                };
                index
            }
            FocusTarget::Cycle { backwards } => match (self.focused, *backwards) {
                (None, false) => 0,
                (None, true) => total - 1,
                (Some(0), true) => total - 1,
                (Some(index), true) => index - 1,
                (Some(index), false) => (index + 1) % total,
            },
        };
        Outcome::Chain(Box::new(SelectFocus {
            target,
            current: 0,
            preserve_focus: matches!(self.target, FocusTarget::Current),
            scroll_index: 0,
            scroll_moves: reveal(&self.entries[target]),
        }))
    }
}

fn reveal(entry: &FocusEntry) -> Vec<(usize, f32)> {
    let mut visible = entry.bounds;
    let mut moves = Vec::new();
    // Inner scrolling changes the target's position inside its outer scrollable.
    // Account for that first, or nested forms can be scrolled past their target.
    for frame in entry.ancestors.iter().rev() {
        visible.y -= frame.translation.y;
        let margin = 4.0_f32.min(frame.bounds.height / 4.0);
        let top = frame.bounds.y + margin;
        let bottom = frame.bounds.y + frame.bounds.height - margin;
        let delta = if visible.height > bottom - top || visible.y < top {
            visible.y - top
        } else if visible.y + visible.height > bottom {
            visible.y + visible.height - bottom
        } else {
            0.0
        };
        let next = (frame.translation.y + delta).clamp(
            0.0,
            (frame.content_bounds.height - frame.bounds.height).max(0.0),
        );
        visible.y -= next - frame.translation.y;
        if (next - frame.translation.y).abs() > f32::EPSILON {
            moves.push((frame.index, next));
        }
    }
    moves
}

struct SelectFocus {
    target: usize,
    current: usize,
    preserve_focus: bool,
    scroll_index: usize,
    scroll_moves: Vec<(usize, f32)>,
}

impl<Message> Operation<Message> for SelectFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if let Some((_, y)) = self
            .scroll_moves
            .iter()
            .find(|(index, _)| *index == self.scroll_index)
        {
            state.scroll_to(AbsoluteOffset {
                x: None,
                y: Some(*y),
            });
        }
        self.scroll_index += 1;
    }

    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        // Passive reveal must not reset a text input's cursor or selection.
        if !self.preserve_focus {
            if self.current == self.target {
                state.focus();
            } else {
                state.unfocus();
            }
        }
        self.current += 1;
    }
}

/// Keep a modal's background visible and retain its widget state, while
/// excluding it from input, widget operations and overlays. Window events
/// still reach it. Removing this wrapper can restore its previous focus;
/// focusing a modal control does not clear focus in this inert subtree.
#[allow(
    dead_code,
    reason = "This identical helper is shared with apps without modal backgrounds"
)]
pub fn inert<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Inert {
        content: content.into(),
        preserve_focus: true,
    })
}

/// Exclude a disabled input from interaction and traversal, and clear its old
/// focus so reenabling cannot create two focused controls. Retain the stock
/// widget's disabled styling (for example, on_input_maybe(None)).
#[allow(
    dead_code,
    reason = "This identical helper is shared with apps without disabled text inputs"
)]
pub fn disabled<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Inert {
        content: content.into(),
        preserve_focus: false,
    })
}

struct Inert<'a, Message, R = Renderer> {
    content: Element<'a, Message, Theme, R>,
    preserve_focus: bool,
}

// Drawing a covered subtree must not advertise its retained keyboard focus.
// Keep this scoped to the draw: cached layout, nested overlays and unwinding
// cannot leave a hidden indicator behind after the inert wrapper is removed.
struct InertPaint<'a>(&'a Tree);

impl<'a> InertPaint<'a> {
    fn new(tree: &'a Tree) -> Self {
        Self::visit(tree, &mut |state| {
            state
                .inert_paint_depth
                .set(state.inert_paint_depth.get() + 1);
        });
        Self(tree)
    }

    fn visit(tree: &Tree, visit: &mut impl FnMut(&FocusState)) {
        if tree.tag == tree::Tag::of::<FocusState>() {
            visit(tree.state.downcast_ref::<FocusState>());
        }
        for child in &tree.children {
            Self::visit(child, visit);
        }
    }
}

impl Drop for InertPaint<'_> {
    fn drop(&mut self) {
        Self::visit(self.0, &mut |state| {
            state
                .inert_paint_depth
                .set(state.inert_paint_depth.get() - 1);
        });
    }
}

impl<Message, R: renderer::Renderer> Widget<Message, Theme, R> for Inert<'_, Message, R> {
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

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &R, limits: &layout::Limits) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &R,
        _operation: &mut dyn Operation,
    ) {
        if !self.preserve_focus {
            self.content.as_widget_mut().operate(
                tree,
                layout,
                renderer,
                &mut operation::focusable::unfocus::<()>(),
            );
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &R,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if !self.preserve_focus {
            self.content.as_widget_mut().operate(
                tree,
                layout,
                renderer,
                &mut operation::focusable::unfocus::<()>(),
            );
        }
        if matches!(event, Event::Window(_)) {
            self.content.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut R,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let _paint = InertPaint::new(tree);
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn page_key(down: bool, modifiers: keyboard::Modifiers) -> Event {
        let named = if down {
            keyboard::key::Named::PageDown
        } else {
            keyboard::key::Named::PageUp
        };
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Code(if down {
                keyboard::key::Code::PageDown
            } else {
                keyboard::key::Code::PageUp
            }),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    pub(in super::super) fn probe_confirmation_pages<'a, Message: Send + 'static>(
        views: [Element<'a, Message>; 2],
        non_confirmation: Option<Element<'a, Message>>,
        down: Task<Message>,
        up: Task<Message>,
        id: &'static str,
        focused: &'static str,
        size: Size,
    ) {
        let [first, replacement] = views;
        use futures::{FutureExt, StreamExt};
        use iced::advanced::renderer::Headless;
        use iced::widget::{Space, container, row, scrollable};

        type Ui<'a, M> = iced_runtime::UserInterface<'a, M, Theme, Renderer>;
        #[derive(Default)]
        struct Probe {
            scrolls: Vec<(Option<Id>, Rectangle, Rectangle, Vector)>,
            focused: Vec<Id>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.scrolls
                    .push((id.cloned(), bounds, content, translation));
            }

            fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.focused.push(id.clone());
                }
            }
        }
        fn apply<M: 'static>(task: Task<M>, ui: &mut Ui<'_, M>, renderer: &Renderer) -> usize {
            let Some(mut actions) = iced_runtime::task::into_stream(task) else {
                return 0;
            };
            let mut count = 0;
            while let Some(action) = actions
                .next()
                .now_or_never()
                .expect("paging is synchronous")
            {
                let iced_runtime::Action::Widget(mut operation) = action else {
                    panic!("paging must not start work or emit application actions");
                };
                loop {
                    ui.operate(renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        Outcome::None | Outcome::Some(()) => break,
                    }
                }
                count += 1;
            }
            count
        }
        fn canvas<'a, M: 'a>(view: Element<'a, M>, size: Size) -> Element<'a, M> {
            row![
                container(view).width(size.width).height(size.height),
                scrollable(Space::new().width(16).height(1200))
                    .id("unrelated-confirmation-probe")
                    .width(16)
                    .height(100),
            ]
            .into()
        }
        fn inspect<M: 'static>(
            ui: &mut Ui<'_, M>,
            renderer: &Renderer,
            id: &'static str,
            focused: &'static str,
        ) -> (Rectangle, Rectangle, Vector) {
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            assert_eq!(probe.focused, [Id::new(focused)]);
            let other = probe
                .scrolls
                .iter()
                .find(|row| row.0.as_ref() == Some(&Id::new("unrelated-confirmation-probe")))
                .expect("independent scrollable");
            assert_eq!(other.3.y, 31.0);
            let target = probe
                .scrolls
                .iter()
                .find(|row| row.0.as_ref() == Some(&Id::new(id)))
                .expect("the real confirmation view has the paging ID");
            assert!(target.1.height > 0.0 && target.2.height > target.1.height);
            (target.1, target.2, target.3)
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut renderer = runtime
            .block_on(<Renderer as Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ))
            .expect("existing CPU renderer supports widget regressions");
        let viewport = Size::new(size.width + 16.0, size.height);
        let mut ui = Ui::build(
            canvas(first, size),
            viewport,
            iced_runtime::user_interface::Cache::default(),
            &mut renderer,
        );
        apply(focus(focused), &mut ui, &renderer);
        apply(
            iced::advanced::widget::operate(operation::scrollable::scroll_to(
                Id::new("unrelated-confirmation-probe"),
                AbsoluteOffset {
                    x: None,
                    y: Some(31.0),
                },
            )),
            &mut ui,
            &renderer,
        );
        let initial = inspect(&mut ui, &renderer, id, focused);
        assert!(initial.0.x >= 0.0 && initial.0.y >= 0.0);
        assert!(initial.0.x + initial.0.width <= size.width + 0.5);
        assert!(initial.0.y + initial.0.height <= size.height + 0.5);
        assert_eq!(initial.2.y, 0.0);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[page_key(true, keyboard::Modifiers::empty())],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "PageDown must not activate the focused confirmation button"
        );
        assert_eq!(apply(down, &mut ui, &renderer), 1);
        let moved = inspect(&mut ui, &renderer, id, focused);
        let extent = (moved.1.height - moved.0.height).max(0.0);
        assert_eq!(
            moved.2.y,
            moved.0.height.min(extent).round(),
            "first page geometry: initial={initial:?}, moved={moved:?}",
        );

        let steps = (extent / moved.0.height).ceil() as usize + 1;
        assert!(steps <= 128);
        for _ in 0..steps {
            apply(scroll_page(id, true), &mut ui, &renderer);
        }
        let end = inspect(&mut ui, &renderer, id, focused);
        assert_eq!(
            end.2.y,
            extent.round(),
            "original tail geometry: end={end:?}",
        );

        // A replacement may retain or reset the stock scroll state. Do not
        // claim a new ID resets it: paging must reach all of the current text.
        let cache = ui.into_cache();
        ui = Ui::build(canvas(replacement, size), viewport, cache, &mut renderer);
        let before_up = inspect(&mut ui, &renderer, id, focused);
        assert_eq!(apply(up, &mut ui, &renderer), 1);
        let after_up = inspect(&mut ui, &renderer, id, focused);
        // Iced rounds the reported translation, but pages its fractional offset.
        // Subtracting a fractional viewport from an already-rounded observation
        // permits either adjacent integer after the second rounding.
        let expected_up = (before_up.2.y - before_up.0.height).max(0.0);
        assert!(
            after_up.2.y == expected_up.floor() || after_up.2.y == expected_up.ceil(),
            "replacement page geometry: before={before_up:?}, after={after_up:?}, expected={expected_up}",
        );
        let steps =
            ((after_up.1.height - after_up.0.height) / after_up.0.height).ceil() as usize + 1;
        assert!(steps <= 128);
        for _ in 0..steps {
            apply(scroll_page(id, false), &mut ui, &renderer);
        }
        assert_eq!(inspect(&mut ui, &renderer, id, focused).2.y, 0.0);
        for _ in 0..steps {
            apply(scroll_page(id, true), &mut ui, &renderer);
        }
        let end = inspect(&mut ui, &renderer, id, focused);
        assert_eq!(
            end.2.y,
            (end.1.height - end.0.height).max(0.0).round(),
            "replacement tail geometry: end={end:?}",
        );

        if let Some(form) = non_confirmation {
            // A page operation already emitted for a confirmation cannot find
            // a subsequently opened input dialog.
            let queued = scroll_page(id, true);
            let cache = ui.into_cache();
            ui = Ui::build(canvas(form, size), viewport, cache, &mut renderer);
            let mut before = Probe::default();
            ui.operate(&renderer, &mut before);
            assert!(
                before
                    .scrolls
                    .iter()
                    .all(|row| row.0.as_ref() != Some(&Id::new(id)))
            );
            assert_eq!(apply(queued, &mut ui, &renderer), 1);
            let mut after = Probe::default();
            ui.operate(&renderer, &mut after);
            assert_eq!(after.scrolls, before.scrolls);
            assert_eq!(after.focused, before.focused);
        }
    }

    fn states(focused: Option<usize>, count: usize) -> Vec<FocusState> {
        (0..count)
            .map(|index| {
                let mut state = FocusState::new(format!("control-{index}").into());
                state.focused = focused == Some(index);
                state
            })
            .collect()
    }

    fn apply(mut operation: Box<dyn Operation<()>>, mut visit: impl FnMut(&mut dyn Operation<()>)) {
        loop {
            visit(operation.as_mut());
            match operation.finish() {
                Outcome::Chain(next) => operation = next,
                Outcome::None => break,
                Outcome::Some(()) => {
                    panic!("Focus traversal must not publish an application action")
                }
            }
        }
    }

    fn cycle(values: &mut [FocusState], backwards: bool) {
        apply(
            Box::new(CountFocus::new(FocusTarget::Cycle { backwards })),
            |operation| {
                for value in &mut *values {
                    operation.focusable(None, Rectangle::default(), value);
                }
            },
        );
    }

    #[test]
    fn traversal_wraps_both_ends_without_an_unfocused_stop() {
        let mut values = states(Some(2), 3);
        cycle(&mut values, false);
        assert_eq!(
            values.iter().map(|v| v.focused).collect::<Vec<_>>(),
            [true, false, false]
        );
        cycle(&mut values, true);
        assert_eq!(
            values.iter().map(|v| v.focused).collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn empty_singleton_and_initial_reverse_traversal_are_defined() {
        cycle(&mut [], true);
        let mut one = states(None, 1);
        cycle(&mut one, false);
        assert!(one[0].focused);
        cycle(&mut one, true);
        assert!(one[0].focused);
        let mut many = states(None, 3);
        cycle(&mut many, true);
        assert_eq!(
            many.iter().map(|v| v.focused).collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn scoped_chained_traversal_never_changes_background_focus() {
        let modal = Id::from("modal");
        let mut background = states(Some(0), 1);
        let mut inside = states(Some(1), 2);
        apply(
            Box::new(operation::scope(
                modal.clone(),
                CountFocus::new(FocusTarget::Cycle { backwards: false }),
            )),
            |operation| {
                operation.container(Some(&Id::from("background")), Rectangle::default());
                operation.traverse(&mut |operation| {
                    operation.focusable(None, Rectangle::default(), &mut background[0]);
                });
                operation.container(Some(&modal), Rectangle::default());
                operation.traverse(&mut |operation| {
                    for value in &mut inside {
                        operation.focusable(None, Rectangle::default(), value);
                    }
                });
            },
        );
        assert!(background[0].focused);
        assert!(inside[0].focused);
        assert!(!inside[1].focused);
    }

    #[test]
    fn disabled_and_replaced_dynamic_controls_do_not_keep_focus() {
        let mut state = FocusState::new("first-group".into());
        state.focus();
        state.reconcile(&"first-group".into(), true, false);
        assert!(state.is_focused());
        state.reconcile(&"different-group".into(), true, false);
        assert!(!state.is_focused());
        state.focus();
        state.reconcile(&"different-group".into(), false, false);
        assert!(!state.is_focused());
    }
    #[derive(Default)]
    struct TestScroll {
        y: f32,
        writes: usize,
    }

    impl operation::Scrollable for TestScroll {
        fn snap_to(&mut self, _: operation::scrollable::RelativeOffset<Option<f32>>) {
            panic!("Focus reveal must not snap unrelated scroll state");
        }

        fn scroll_to(&mut self, offset: AbsoluteOffset<Option<f32>>) {
            assert!(
                offset.x.is_none(),
                "Vertical forms must preserve horizontal offsets"
            );
            self.y = offset.y.expect("Reveal requires a vertical target");
            self.writes += 1;
        }

        fn scroll_by(&mut self, _: AbsoluteOffset, _: Rectangle, _: Rectangle) {
            panic!("Focus reveal uses bounded absolute positions");
        }
    }

    fn rect(y: f32, height: f32) -> Rectangle {
        Rectangle {
            x: 0.0,
            y,
            width: 100.0,
            height,
        }
    }

    #[test]
    fn nested_reveal_moves_only_ancestors_and_accounts_for_inner_scroll_first() {
        let mut outer = TestScroll::default();
        let mut inner = TestScroll::default();
        let mut unrelated = TestScroll { y: 37.0, writes: 0 };
        let mut target = FocusState::new("target".into());
        let mut sibling = FocusState::new("sibling".into());
        apply(
            Box::new(CountFocus::new(FocusTarget::Id("target".into()))),
            |operation| {
                operation.scrollable(
                    None,
                    rect(0.0, 100.0),
                    rect(0.0, 600.0),
                    Vector::new(0.0, outer.y),
                    &mut outer,
                );
                operation.traverse(&mut |operation| {
                    operation.scrollable(
                        None,
                        rect(200.0, 100.0),
                        rect(200.0, 400.0),
                        Vector::new(0.0, inner.y),
                        &mut inner,
                    );
                    operation.traverse(&mut |operation| {
                        operation.focusable(
                            Some(&Id::from("target")),
                            rect(550.0, 20.0),
                            &mut target,
                        );
                    });
                });
                operation.scrollable(
                    None,
                    rect(0.0, 80.0),
                    rect(0.0, 400.0),
                    Vector::new(0.0, unrelated.y),
                    &mut unrelated,
                );
                operation.traverse(&mut |operation| {
                    operation.focusable(
                        Some(&Id::from("sibling")),
                        rect(200.0, 20.0),
                        &mut sibling,
                    );
                });
            },
        );
        assert_eq!(inner.y, 274.0);
        assert_eq!(outer.y, 200.0);
        assert_eq!(unrelated.y, 37.0);
        assert_eq!(unrelated.writes, 0);
        assert!(target.focused);
        assert!(!sibling.focused);
        let visible_y = 550.0 - inner.y - outer.y;
        assert!((4.0..=76.0).contains(&visible_y));
    }

    #[test]
    fn absent_explicit_focus_clears_active_focus_without_scrolling() {
        let mut control = FocusState::new("present".into());
        control.focus();
        let mut scroll = TestScroll { y: 28.0, writes: 0 };
        apply(
            Box::new(CountFocus::new(FocusTarget::Id("absent".into()))),
            |operation| {
                operation.scrollable(
                    None,
                    rect(0.0, 100.0),
                    rect(0.0, 600.0),
                    Vector::new(0.0, scroll.y),
                    &mut scroll,
                );
                operation.traverse(&mut |operation| {
                    operation.focusable(
                        Some(&Id::from("present")),
                        rect(400.0, 20.0),
                        &mut control,
                    );
                });
            },
        );
        assert!(!control.focused);
        assert_eq!(scroll.y, 28.0);
        assert_eq!(scroll.writes, 0);
    }
    #[derive(Default)]
    struct ProbeRenderer {
        borders: Vec<f32>,
        panic_on_quad: bool,
    }

    impl renderer::Renderer for ProbeRenderer {
        fn start_layer(&mut self, _: Rectangle) {}
        fn end_layer(&mut self) {}
        fn start_transformation(&mut self, _: iced::Transformation) {}
        fn end_transformation(&mut self) {}
        fn reset(&mut self, _: Rectangle) {}
        fn fill_quad(&mut self, quad: renderer::Quad, _: impl Into<iced::Background>) {
            assert!(
                !self.panic_on_quad,
                "deliberate stock-button drawing failure"
            );
            self.borders.push(quad.border.width);
        }
        fn allocate_image(
            &mut self,
            _: &iced::advanced::image::Handle,
            _: impl FnOnce(Result<iced::advanced::image::Allocation, iced::advanced::image::Error>)
            + Send
            + 'static,
        ) {
            panic!("These stock-button event tests do not allocate images");
        }
    }

    type ProbeControl = KeyboardControl<'static, u8, ProbeRenderer>;

    fn probe_control(id: impl Into<Id>, enabled: bool, temporary: bool) -> ProbeControl {
        let content = iced::widget::button(iced::widget::Space::new().width(80).height(30))
            .on_press_maybe(enabled.then_some(7))
            .into();
        KeyboardControl {
            id: id.into(),
            on_activate: enabled.then_some(7),
            temporarily_disabled: temporary,
            content,
        }
    }

    fn probe_tree(control: &ProbeControl) -> Tree {
        Tree::new(control as &dyn Widget<u8, Theme, ProbeRenderer>)
    }

    type ProbeElement = Element<'static, u8, Theme, ProbeRenderer>;

    fn responsive_focus_probe() -> ProbeElement {
        iced::widget::responsive(|_| Element::new(probe_control("trigger", true, false))).into()
    }

    fn paint_probe(
        widget: &dyn Widget<u8, Theme, ProbeRenderer>,
        tree: &Tree,
        node: &layout::Node,
        panic_on_quad: bool,
    ) -> Vec<f32> {
        let mut renderer = ProbeRenderer {
            panic_on_quad,
            ..ProbeRenderer::default()
        };
        widget.draw(
            tree,
            &mut renderer,
            &Theme::Light,
            &renderer::Style::default(),
            Layout::new(node),
            mouse::Cursor::Unavailable,
            &Rectangle::with_size(Size::new(520.0, 480.0)),
        );
        renderer.borders
    }

    #[derive(Default)]
    struct FocusIds(Vec<Option<Id>>);

    impl Operation for FocusIds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
            if state.is_focused() {
                self.0.push(id.cloned());
            }
        }
    }

    fn probe_widget_focus(
        widget: &mut dyn Widget<u8, Theme, ProbeRenderer>,
        tree: &mut Tree,
        node: &layout::Node,
    ) -> Vec<Option<Id>> {
        let mut focus = FocusIds::default();
        widget.operate(
            tree,
            Layout::new(node),
            &ProbeRenderer::default(),
            &mut focus,
        );
        focus.0
    }

    fn probe_widget_enter(
        widget: &mut dyn Widget<u8, Theme, ProbeRenderer>,
        tree: &mut Tree,
        node: &layout::Node,
    ) -> Vec<u8> {
        let mut messages = Vec::new();
        widget.update(
            tree,
            &probe_key(keyboard::key::Named::Enter, true, false),
            Layout::new(node),
            mouse::Cursor::Unavailable,
            &ProbeRenderer::default(),
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(520.0, 480.0)),
        );
        messages
    }

    #[test]
    fn inert_responsive_button_hides_only_ring_and_restores_exact_focus() {
        let mut covered = Inert {
            content: responsive_focus_probe(),
            preserve_focus: true,
        };
        let mut tree = Tree::new(covered.content.as_widget());
        let renderer = ProbeRenderer::default();
        let node = covered.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(520.0, 480.0)),
        );
        let stock = paint_probe(covered.content.as_widget(), &tree, &node, false);
        apply(
            Box::new(CountFocus::new(FocusTarget::Id("trigger".into()))),
            |operation| {
                covered.content.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    operation,
                );
            },
        );
        let focused = paint_probe(covered.content.as_widget(), &tree, &node, false);
        assert_eq!(&focused[..stock.len()], stock.as_slice());
        assert_eq!(&focused[stock.len()..], [3.0, 1.0]);

        for _ in 0..2 {
            assert_eq!(paint_probe(&covered, &tree, &node, false), stock);
            assert!(probe_widget_focus(&mut covered, &mut tree, &node).is_empty());
            assert!(probe_widget_enter(&mut covered, &mut tree, &node).is_empty());
            covered.operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::focusable::unfocus::<()>(),
            );
            assert_eq!(
                probe_widget_focus(covered.content.as_widget_mut(), &mut tree, &node),
                [Some(Id::new("trigger"))],
            );
        }

        // Remove only the wrapper: no new layout or focus operation repairs paint.
        assert_eq!(
            paint_probe(covered.content.as_widget(), &tree, &node, false),
            focused
        );
        assert_eq!(
            probe_widget_enter(covered.content.as_widget_mut(), &mut tree, &node),
            [7],
        );
    }

    #[test]
    fn nested_inert_paint_scopes_restore_after_cached_tree_reuse() {
        let mut content = responsive_focus_probe();
        let mut tree = Tree::new(content.as_widget());
        let renderer = ProbeRenderer::default();
        let limits = layout::Limits::new(Size::ZERO, Size::new(520.0, 480.0));
        let node = content
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let stock = paint_probe(content.as_widget(), &tree, &node, false);
        apply(
            Box::new(CountFocus::new(FocusTarget::Id("trigger".into()))),
            |operation| {
                content.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    operation,
                );
            },
        );
        let focused = paint_probe(content.as_widget(), &tree, &node, false);
        let covered = Inert {
            content: Element::new(Inert {
                content,
                preserve_focus: true,
            }),
            preserve_focus: true,
        };
        for _ in 0..2 {
            assert_eq!(paint_probe(&covered, &tree, &node, false), stock);
        }
        drop(covered);
        let mut restored = responsive_focus_probe();
        restored.as_widget_mut().diff(&mut tree);
        let restored_node = restored
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            probe_widget_focus(restored.as_widget_mut(), &mut tree, &restored_node),
            [Some(Id::new("trigger"))],
        );
        assert_eq!(
            paint_probe(restored.as_widget(), &tree, &restored_node, false),
            focused
        );
    }

    #[test]
    fn inert_paint_unwind_restores_the_ring_without_layout_or_refocus() {
        let mut covered = Inert {
            content: responsive_focus_probe(),
            preserve_focus: true,
        };
        let mut tree = Tree::new(covered.content.as_widget());
        let renderer = ProbeRenderer::default();
        let node = covered.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(520.0, 480.0)),
        );
        apply(
            Box::new(CountFocus::new(FocusTarget::Id("trigger".into()))),
            |operation| {
                covered.content.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    operation,
                );
            },
        );
        let focused = paint_probe(covered.content.as_widget(), &tree, &node, false);
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            paint_probe(&covered, &tree, &node, true)
        }));
        assert!(failure.is_err());
        assert_eq!(
            paint_probe(covered.content.as_widget(), &tree, &node, false),
            focused
        );
        assert_eq!(
            probe_widget_focus(covered.content.as_widget_mut(), &mut tree, &node),
            [Some(Id::new("trigger"))],
        );
    }

    fn probe_focused(tree: &Tree) -> bool {
        tree.state.downcast_ref::<FocusState>().focused
    }

    fn probe_send(
        control: &mut ProbeControl,
        tree: &mut Tree,
        event: Event,
        cursor: mouse::Cursor,
    ) -> (Vec<u8>, bool) {
        let renderer = ProbeRenderer::default();
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let node = control.layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        control.update(
            tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        let captured = shell.is_event_captured();
        (messages, captured)
    }

    fn probe_key(named: keyboard::key::Named, pressed: bool, repeat: bool) -> Event {
        let key = keyboard::Key::Named(named);
        let physical_key = keyboard::key::Physical::Code(match named {
            keyboard::key::Named::Enter => keyboard::key::Code::Enter,
            keyboard::key::Named::Space => keyboard::key::Code::Space,
            _ => unreachable!(),
        });
        if pressed {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat,
            })
        } else {
            Event::Keyboard(keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
            })
        }
    }

    fn probe_traverse(controls: &mut [ProbeControl], trees: &mut [Tree], target: FocusTarget) {
        let renderer = ProbeRenderer::default();
        apply(Box::new(CountFocus::new(target)), |operation| {
            for (control, tree) in controls.iter_mut().zip(trees.iter_mut()) {
                let node = control.layout(
                    tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(200.0, 100.0)),
                );
                control.operate(tree, Layout::new(&node), &renderer, operation);
            }
        });
    }

    #[test]
    fn temporary_disable_keeps_ring_but_cannot_replay_held_activation() {
        for key in [keyboard::key::Named::Enter, keyboard::key::Named::Space] {
            let mut control = probe_control("action", true, false);
            let mut tree = probe_tree(&control);
            tree.state.downcast_mut::<FocusState>().focus();
            let (messages, _) = probe_send(
                &mut control,
                &mut tree,
                probe_key(key, true, false),
                mouse::Cursor::Unavailable,
            );
            assert_eq!(messages, [7]);

            control = probe_control("action", false, true);
            control.diff(&mut tree);
            assert!(probe_focused(&tree));
            for repeat in [false, true] {
                let (messages, captured) = probe_send(
                    &mut control,
                    &mut tree,
                    probe_key(key, true, repeat),
                    mouse::Cursor::Unavailable,
                );
                assert!(messages.is_empty());
                assert!(captured, "disabled activation must not reach an ancestor");
            }
            let mut renderer = ProbeRenderer::default();
            let bounds = Rectangle::with_size(Size::new(200.0, 100.0));
            let node = control.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            control.draw(
                &tree,
                &mut renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &bounds,
            );
            assert!(renderer.borders.ends_with(&[3.0, 1.0]));

            control = probe_control("action", true, false);
            control.diff(&mut tree);
            for event in [probe_key(key, true, true), probe_key(key, false, false)] {
                assert!(
                    probe_send(&mut control, &mut tree, event, mouse::Cursor::Unavailable)
                        .0
                        .is_empty()
                );
            }
            assert_eq!(
                probe_send(
                    &mut control,
                    &mut tree,
                    probe_key(key, true, false),
                    mouse::Cursor::Unavailable
                )
                .0,
                [7]
            );
        }
    }

    #[test]
    fn disabling_a_pressed_stock_button_cancels_its_later_release() {
        for temporary in [false, true] {
            let mut control = probe_control("action", true, false);
            let mut tree = probe_tree(&control);
            let cursor = mouse::Cursor::Available(iced::Point::new(5.0, 5.0));
            let pressed = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
            let released = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
            assert!(
                probe_send(&mut control, &mut tree, pressed.clone(), cursor)
                    .0
                    .is_empty()
            );
            control = probe_control("action", false, temporary);
            control.diff(&mut tree);
            assert!(
                probe_send(&mut control, &mut tree, released.clone(), cursor)
                    .0
                    .is_empty()
            );
            control = probe_control("action", true, false);
            control.diff(&mut tree);
            assert!(
                probe_send(&mut control, &mut tree, released.clone(), cursor)
                    .0
                    .is_empty()
            );
            assert!(
                probe_send(&mut control, &mut tree, pressed, cursor)
                    .0
                    .is_empty()
            );
            assert_eq!(probe_send(&mut control, &mut tree, released, cursor).0, [7]);
        }
    }

    #[test]
    fn window_blur_cancels_held_pointer_press_without_losing_focus() {
        let position = iced::Point::new(5.0, 5.0);
        let cursor = mouse::Cursor::Available(position);
        for (pressed, released) in [
            (
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ),
            (
                Event::Touch(touch::Event::FingerPressed {
                    id: touch::Finger(1),
                    position,
                }),
                Event::Touch(touch::Event::FingerLifted {
                    id: touch::Finger(1),
                    position,
                }),
            ),
        ] {
            let mut control = probe_control("action", true, false);
            let mut tree = probe_tree(&control);
            let (messages, captured) =
                probe_send(&mut control, &mut tree, pressed.clone(), cursor);
            assert!(messages.is_empty());
            assert!(captured, "the stock button must receive the initial press");
            assert!(probe_focused(&tree));

            for event in [
                Event::Window(window::Event::Unfocused),
                Event::Window(window::Event::Focused),
            ] {
                assert!(
                    probe_send(&mut control, &mut tree, event, cursor)
                        .0
                        .is_empty()
                );
                assert!(probe_focused(&tree), "window focus must retain control focus");
            }
            assert!(
                probe_send(&mut control, &mut tree, released.clone(), cursor)
                    .0
                    .is_empty(),
                "a release after window blur must not complete the old press: {released:?}"
            );
            assert!(probe_focused(&tree));
            assert_eq!(
                probe_send(
                    &mut control,
                    &mut tree,
                    probe_key(keyboard::key::Named::Enter, true, false),
                    mouse::Cursor::Unavailable,
                )
                .0,
                [7],
                "the retained focus must still support keyboard activation"
            );

            assert!(
                probe_send(&mut control, &mut tree, pressed, cursor)
                    .0
                    .is_empty()
            );
            assert_eq!(probe_send(&mut control, &mut tree, released, cursor).0, [7]);
            assert!(probe_focused(&tree));
        }
    }

    #[test]
    fn window_blur_keeps_button_text_ready_to_draw_without_relayout() {
        use iced::advanced::renderer::Headless;
        type TextState = iced::advanced::text::paragraph::Plain<
            <Renderer as iced::advanced::text::Renderer>::Paragraph,
        >;

        let mut renderer = futures::executor::block_on(<Renderer as Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        ))
        .expect("the CPU renderer supports stock text-button tests");
        let mut control: KeyboardControl<'_, u8> = KeyboardControl {
            id: Id::new("refresh"),
            on_activate: Some(7),
            temporarily_disabled: false,
            content: iced::widget::button(iced::widget::text("Refresh"))
                .on_press(7)
                .into(),
        };
        let mut tree = Tree::new(&control as &dyn Widget<u8, Theme, Renderer>);
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let node = control.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let bounds = tree.children[0].children[0]
            .state
            .downcast_ref::<TextState>()
            .min_bounds();
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
        let cursor = mouse::Cursor::Available(iced::Point::new(5.0, 5.0));
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Window(window::Event::Unfocused),
            Event::Window(window::Event::Focused),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut messages = Vec::new();
            control.update(
                &mut tree,
                &event,
                Layout::new(&node),
                cursor,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert!(messages.is_empty());
            assert!(probe_focused(&tree));
            let text = tree.children[0].children[0].state.downcast_ref::<TextState>();
            assert_eq!(text.content(), "Refresh");
            assert_eq!(text.min_bounds(), bounds);
            control.draw(
                &tree,
                &mut renderer,
                &Theme::Light,
                &renderer::Style::default(),
                Layout::new(&node),
                cursor,
                &viewport,
            );
        }
    }

    pub(in super::super) fn probe_replacement_release(
        original: impl Into<Id>,
        replacement: impl Into<Id>,
    ) -> (bool, Vec<u8>) {
        let mut control = probe_control(original, true, false);
        let mut tree = probe_tree(&control);
        let cursor = mouse::Cursor::Available(iced::Point::new(5.0, 5.0));
        let pressed = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let released = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        assert!(
            probe_send(&mut control, &mut tree, pressed.clone(), cursor)
                .0
                .is_empty()
        );
        assert!(probe_focused(&tree));
        control = probe_control(replacement, true, false);
        control.diff(&mut tree);
        let focused = probe_focused(&tree);
        let messages = probe_send(&mut control, &mut tree, released.clone(), cursor).0;
        // Replacing a target cancels only the old press, not future activation.
        assert!(
            probe_send(&mut control, &mut tree, pressed, cursor)
                .0
                .is_empty()
        );
        assert_eq!(probe_send(&mut control, &mut tree, released, cursor).0, [7]);
        (focused, messages)
    }

    #[test]
    fn replacing_a_pressed_control_cannot_retarget_its_release() {
        let (focused, messages) = probe_replacement_release("original", "different-target");
        assert!(!focused);
        assert!(messages.is_empty());
    }

    #[test]
    fn traversal_leaves_pending_focus_and_skips_other_disabled_controls() {
        for backwards in [false, true] {
            let mut controls = vec![
                probe_control("first", true, false),
                probe_control("pending", true, false),
                probe_control("skipped", false, true),
                probe_control("last", true, false),
            ];
            let mut trees: Vec<_> = controls.iter().map(probe_tree).collect();
            trees[1].state.downcast_mut::<FocusState>().focus();
            controls[1] = probe_control("pending", false, true);
            controls[1].diff(&mut trees[1]);
            probe_traverse(&mut controls, &mut trees, FocusTarget::Cycle { backwards });
            let expected = if backwards { 0 } else { 3 };
            assert!(probe_focused(&trees[expected]));
            controls[1] = probe_control("pending", true, false);
            controls[1].diff(&mut trees[1]);
            assert_eq!(trees.iter().filter(|tree| probe_focused(tree)).count(), 1);
            assert!(!probe_focused(&trees[1]));
        }
    }

    #[test]
    fn explicit_focus_and_pointer_leave_no_hidden_pending_focus() {
        for pointer in [false, true] {
            let mut controls = vec![
                probe_control("pending", true, false),
                probe_control("other", true, false),
            ];
            let mut trees: Vec<_> = controls.iter().map(probe_tree).collect();
            trees[0].state.downcast_mut::<FocusState>().focus();
            controls[0] = probe_control("pending", false, true);
            controls[0].diff(&mut trees[0]);
            if pointer {
                let event = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
                probe_send(
                    &mut controls[0],
                    &mut trees[0],
                    event.clone(),
                    mouse::Cursor::Unavailable,
                );
                probe_send(
                    &mut controls[1],
                    &mut trees[1],
                    event,
                    mouse::Cursor::Available(iced::Point::new(5.0, 5.0)),
                );
            } else {
                probe_traverse(&mut controls, &mut trees, FocusTarget::Id("other".into()));
            }
            controls[0] = probe_control("pending", true, false);
            controls[0].diff(&mut trees[0]);
            assert!(!probe_focused(&trees[0]));
            assert!(probe_focused(&trees[1]));
        }
    }

    #[test]
    fn replacement_or_hard_disable_clears_pending_focus() {
        for replacement in [false, true] {
            let mut control = probe_control("original", true, false);
            let mut tree = probe_tree(&control);
            tree.state.downcast_mut::<FocusState>().focus();
            control = probe_control("original", false, true);
            control.diff(&mut tree);
            assert!(probe_focused(&tree));
            control = if replacement {
                probe_control("replacement", false, true)
            } else {
                probe_control("original", false, false)
            };
            control.diff(&mut tree);
            assert!(!probe_focused(&tree));
        }
    }
}
