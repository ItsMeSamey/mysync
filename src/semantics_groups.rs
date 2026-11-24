//! Explicit container semantics over the existing widget tree; no input changes.
#![forbid(unsafe_code)]
use iced::advanced::widget::operation::Operation;
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector};
use iced_winit::accessibility::{
    GroupRole, OpaqueId, SemanticGroup, SemanticGroupEnd, SemanticText, TextRole,
};

pub(crate) fn group<'a, Message: 'a>(
    key: impl Into<Id>,
    role: GroupRole,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(GroupWidget {
        key: key.into(),
        role,
        label,
        content: content.into(),
    })
}
struct GroupWidget<'a, Message, R = Renderer> {
    key: Id,
    role: GroupRole,
    label: String,
    content: Element<'a, Message, Theme, R>,
}
struct GroupState {
    key: Id,
    identity: OpaqueId,
}
impl<Message, R: renderer::Renderer> GroupWidget<'_, Message, R> {
    fn reconcile(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<GroupState>();
        if state.key != self.key {
            *state = GroupState {
                key: self.key.clone(),
                identity: OpaqueId::new(),
            };
        }
    }
}
impl<Message, R: renderer::Renderer> Widget<Message, Theme, R> for GroupWidget<'_, Message, R> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<GroupState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(GroupState {
            key: self.key.clone(),
            identity: OpaqueId::new(),
        })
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
        let identity = tree.state.downcast_ref::<GroupState>().identity;
        let mut begin = SemanticGroup {
            identity,
            role: self.role,
            label: self.label.clone(),
        };
        operation.custom(Some(&self.key), layout.bounds(), &mut begin);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        operation.custom(
            Some(&self.key),
            layout.bounds(),
            &mut SemanticGroupEnd { identity },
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
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.reconcile(tree);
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
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &R,
    ) -> mouse::Interaction {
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
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

/// Deliberate normal visible text, not automatic descendant extraction.
pub(crate) fn text<'a, Message: 'a>(
    key: impl Into<Id>,
    role: TextRole,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(TextWidget {
        key: key.into(),
        role,
        value,
        announce,
        content: content.into(),
    })
}
struct TextWidget<'a, Message, R = Renderer> {
    key: Id,
    role: TextRole,
    value: String,
    announce: bool,
    content: Element<'a, Message, Theme, R>,
}
struct TextState {
    key: Id,
    identity: OpaqueId,
    occurrence: OpaqueId,
}
impl<Message, R: renderer::Renderer> TextWidget<'_, Message, R> {
    fn reconcile(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<TextState>();
        if state.key != self.key {
            *state = TextState {
                key: self.key.clone(),
                identity: OpaqueId::new(),
                occurrence: OpaqueId::new(),
            };
        }
    }
}
impl<Message, R: renderer::Renderer> Widget<Message, Theme, R> for TextWidget<'_, Message, R> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<TextState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(TextState {
            key: self.key.clone(),
            identity: OpaqueId::new(),
            occurrence: OpaqueId::new(),
        })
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
        let state = tree.state.downcast_ref::<TextState>();
        let mut text = SemanticText {
            identity: state.identity,
            occurrence: state.occurrence,
            role: self.role,
            value: self.value.clone(),
            announce: self.announce,
        };
        operation.custom(Some(&self.key), layout.bounds(), &mut text);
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
        self.reconcile(tree);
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
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &R,
    ) -> mouse::Interaction {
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
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}
