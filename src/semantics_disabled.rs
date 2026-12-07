//! Pending form exposure: readable explicit semantics, no input or focus.
//! Modal backgrounds must continue to use keyboard::inert and stay excluded.
#![forbid(unsafe_code)]
use iced::advanced::widget::{Id, Operation, Tree, operation, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector};
use iced_winit::accessibility::{
    SemanticControl, SemanticField, SemanticGroup, SemanticGroupEnd, SemanticRoleControl,
    SemanticText,
};
use std::any::Any;

pub(crate) fn disabled<'a, M: 'a>(content: impl Into<Element<'a, M>>) -> Element<'a, M> {
    Element::new(Disabled {
        content: content.into(),
    })
}
struct Disabled<'a, M, R = Renderer> {
    content: Element<'a, M, Theme, R>,
}

/// Forward only explicit public semantic markers. Do not forward the private
/// CurrentField mutation probe, raw text/editor operations, or focus admission.
/// Ordinary scroll state remains available for guarded ScrollIntoView.
struct ReadOnlySemantics<'a> {
    inner: &'a mut dyn Operation,
}
impl Operation for ReadOnlySemantics<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        self.inner
            .traverse(&mut |operation| visit(&mut ReadOnlySemantics { inner: operation }));
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.inner.container(id, bounds);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        self.inner
            .scrollable(id, bounds, content, translation, state);
    }
    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn operation::Focusable) {
        state.unfocus();
    }
    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(control) = state.downcast_mut::<SemanticControl>() {
            control.enabled = false;
            control.focused = false;
            control.activate = None;
            self.inner.custom(id, bounds, control);
        } else if let Some(role) = state.downcast_mut::<SemanticRoleControl>() {
            role.control.enabled = false;
            role.control.focused = false;
            role.control.activate = None;
            self.inner.custom(id, bounds, role);
        } else if let Some(field) = state.downcast_mut::<SemanticField>() {
            field.enabled = false;
            field.focused = false;
            field.edit = None;
            self.inner.custom(id, bounds, field);
        } else if state.is::<SemanticGroup>()
            || state.is::<SemanticGroupEnd>()
            || state.is::<SemanticText>()
        {
            self.inner.custom(id, bounds, state);
        }
    }
}
impl<M, R: renderer::Renderer> Widget<M, Theme, R> for Disabled<'_, M, R> {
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
        let node = self.content.as_widget_mut().layout(tree, renderer, limits);
        self.content.as_widget_mut().operate(
            tree,
            Layout::new(&node),
            renderer,
            &mut operation::focusable::unfocus::<()>(),
        );
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &R,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            tree,
            layout,
            renderer,
            &mut operation::focusable::unfocus::<()>(),
        );
        self.content.as_widget_mut().operate(
            tree,
            layout,
            renderer,
            &mut ReadOnlySemantics { inner: operation },
        );
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &R,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().operate(
            tree,
            layout,
            renderer,
            &mut operation::focusable::unfocus::<()>(),
        );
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
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
    // No interactive mouse hint or overlay. Disabled stock styling is still
    // selected by the existing view, as with keyboard::disabled.
}
