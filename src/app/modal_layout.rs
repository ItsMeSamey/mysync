//! Content-sized dialogs using the actual bounded body layout.
//!
//! The first layout retains the normal Fill body, so flex reserves the header
//! and footer before assigning its budget. A short body then gives back only
//! measured unused space. Long/error bodies retain that original scroll budget.
use iced::advanced::widget::{Id, Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector};

pub(super) fn fit<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    body: impl Into<Id>,
) -> Element<'a, Message> {
    Element::new(ContentSized {
        content: content.into(),
        body: Some(body.into()),
    })
}

/// Let scroll content report its intrinsic height instead of inheriting the
/// viewport's minimum height. Width constraints and the finite scroll budget
/// remain intact; the Scrollable itself still fills the assigned viewport.
pub(super) fn intrinsic_body<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(ContentSized {
        content: content.into(),
        body: None,
    })
}

struct ContentSized<'a, Message> {
    content: Element<'a, Message>,
    body: Option<Id>,
}

struct BodyMeasure<'a> {
    id: &'a Id,
    unused_height: Option<f32>,
}

impl Operation for BodyMeasure<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _: Vector,
        _: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id == Some(self.id) {
            self.unused_height = Some((bounds.height - content_bounds.height).max(0.0));
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for ContentSized<'_, Message> {
    // Transparent forwarding keeps the child's state/tree positions unchanged.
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
        let Some(body) = &self.body else {
            let intrinsic = layout::Limits::with_compression(
                Size::new(limits.min().width, 0.0),
                limits.max(),
                limits.compression(),
            );
            return self
                .content
                .as_widget_mut()
                .layout(tree, renderer, &intrinsic);
        };
        let bounded = self.content.as_widget_mut().layout(tree, renderer, limits);
        let mut measure = BodyMeasure {
            id: body,
            unused_height: None,
        };
        self.content
            .as_widget_mut()
            .operate(tree, Layout::new(&bounded), renderer, &mut measure);
        if let Some(unused) = measure.unused_height
            && unused.is_finite()
            && unused > f32::EPSILON
        {
            let target = bounded.size().height - unused;
            if target.is_finite() && target >= 0.0 {
                return self.content.as_widget_mut().layout(
                    tree,
                    renderer,
                    &limits.max_height(target),
                );
            }
        }
        bounded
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
