//! Explicit native semantics for the non-sensitive Refresh button only.
//! No automatic text, identifier, form-value, or error-message harvesting.
#![forbid(unsafe_code)]

use iced::advanced::widget::operation::{Focusable, Operation};
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Subscription, Theme, Vector};
use iced_winit::accessibility::{ActionPermit, OpaqueId, SemanticControl, SemanticRoot};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// The only value queued by a native activation. It contains no app message,
/// saved target, text value, credential, or account identifier.
#[derive(Clone)]
pub struct RefreshRequest {
    permit: ActionPermit,
    epoch: OpaqueId,
}

impl fmt::Debug for RefreshRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RefreshRequest(..)")
    }
}

struct Registration {
    identity: OpaqueId,
    sender: mpsc::Sender<RefreshRequest>,
}

struct Broker {
    alive: AtomicBool,
    current: Mutex<Option<Registration>>,
}

/// Sole app-state owner. The subscription and temporary widget callbacks keep
/// weak references, so neither can extend this owner's lifetime.
pub(super) struct RefreshAccessibility {
    identity: OpaqueId,
    epoch: OpaqueId,
    broker: Arc<Broker>,
}

impl RefreshAccessibility {
    pub(super) fn new() -> Self {
        Self {
            identity: OpaqueId::new(),
            epoch: OpaqueId::new(),
            broker: Arc::new(Broker {
                alive: AtomicBool::new(true),
                current: Mutex::new(None),
            }),
        }
    }

    /// Called after a reducer changes Refresh visibility, enablement, shutdown
    /// state, or account ownership. A new opaque token rejects disable/re-enable
    /// ABA even when multiple messages precede the next rendered frame.
    pub(super) fn invalidate(&mut self) {
        self.epoch = OpaqueId::new();
    }

    pub(super) fn accept(&self, request: RefreshRequest) -> bool {
        self.epoch == request.epoch
            && self.broker.alive.load(Ordering::Acquire)
            && request.permit.consume()
    }

    pub(super) fn subscription(&self) -> Subscription<RefreshRequest> {
        Subscription::run_with(
            StreamIdentity {
                identity: self.identity,
                broker: Arc::downgrade(&self.broker),
            },
            request_stream,
        )
    }
}

impl Drop for RefreshAccessibility {
    fn drop(&mut self) {
        self.broker.alive.store(false, Ordering::Release);
        if let Ok(mut current) = self.broker.current.lock() {
            let _ = current.take();
        }
    }
}

#[derive(Clone)]
struct Publisher {
    broker: Weak<Broker>,
    epoch: OpaqueId,
}

impl Publisher {
    fn publish(self, permit: ActionPermit) -> bool {
        let Some(broker) = self.broker.upgrade() else {
            return false;
        };
        let Ok(current) = broker.current.lock() else {
            return false;
        };
        if !broker.alive.load(Ordering::Acquire) {
            return false;
        }
        current.as_ref().is_some_and(|registration| {
            registration
                .sender
                .try_send(RefreshRequest {
                    permit,
                    epoch: self.epoch,
                })
                .is_ok()
        })
    }
}

#[derive(Clone)]
struct StreamIdentity {
    identity: OpaqueId,
    broker: Weak<Broker>,
}

impl Hash for StreamIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity.hash(state);
    }
}

/// At most one unconsumed activation is queued. Dropping the subscription
/// unregisters this exact receiver; there is no spawned worker or timer.
struct RequestStream {
    receiver: mpsc::Receiver<RefreshRequest>,
    broker: Weak<Broker>,
    registration: OpaqueId,
}

fn request_stream(source: &StreamIdentity) -> RequestStream {
    let (sender, receiver) = mpsc::channel(1);
    let registration = OpaqueId::new();
    if let Some(broker) = source.broker.upgrade()
        && let Ok(mut current) = broker.current.lock()
        && broker.alive.load(Ordering::Acquire)
    {
        *current = Some(Registration {
            identity: registration,
            sender,
        });
    }
    RequestStream {
        receiver,
        broker: source.broker.clone(),
        registration,
    }
}

impl futures::Stream for RequestStream {
    type Item = RefreshRequest;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().receiver.poll_recv(cx)
    }
}

impl Drop for RequestStream {
    fn drop(&mut self) {
        if let Some(broker) = self.broker.upgrade()
            && let Ok(mut current) = broker.current.lock()
            && current
                .as_ref()
                .is_some_and(|registration| registration.identity == self.registration)
        {
            let _ = current.take();
        }
    }
}

pub(super) fn refresh_control<'a, Message: 'a>(
    owner: &RefreshAccessibility,
    keyboard_id: Id,
    enabled: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(RefreshControl {
        identity: owner.identity,
        epoch: owner.epoch,
        keyboard_id,
        enabled,
        publisher: Publisher {
            broker: Arc::downgrade(&owner.broker),
            epoch: owner.epoch,
        },
        content: content.into(),
    })
}

struct RefreshControl<'a, Message, R = Renderer> {
    identity: OpaqueId,
    epoch: OpaqueId,
    keyboard_id: Id,
    enabled: bool,
    publisher: Publisher,
    content: Element<'a, Message, Theme, R>,
}

struct SemanticState {
    identity: OpaqueId,
    epoch: OpaqueId,
    keyboard_id: Id,
    enabled: bool,
    occurrence: OpaqueId,
}

impl<Message, R: renderer::Renderer> RefreshControl<'_, Message, R> {
    fn initial_state(&self) -> SemanticState {
        SemanticState {
            identity: self.identity,
            epoch: self.epoch,
            keyboard_id: self.keyboard_id.clone(),
            enabled: self.enabled,
            occurrence: OpaqueId::new(),
        }
    }

    fn reconcile(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<SemanticState>();
        if state.identity != self.identity
            || state.epoch != self.epoch
            || state.keyboard_id != self.keyboard_id
            || state.enabled != self.enabled
        {
            *state = self.initial_state();
        }
    }
}

struct FocusProbe<'a> {
    target: &'a Id,
    focused: bool,
}

impl Operation for FocusProbe<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(&mut self, id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        if id == Some(self.target) {
            self.focused |= state.is_focused();
        }
    }
}

impl<Message, R: renderer::Renderer> Widget<Message, Theme, R> for RefreshControl<'_, Message, R> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SemanticState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(self.initial_state())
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
        let mut focus = FocusProbe {
            target: &self.keyboard_id,
            focused: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut focus);
        let occurrence = tree.state.downcast_ref::<SemanticState>().occurrence;
        let publisher = self.publisher.clone();
        let mut control = SemanticControl {
            identity: self.identity,
            occurrence,
            label: "Refresh".to_owned(),
            enabled: self.enabled,
            focused: focus.focused,
            activate: self.enabled.then(|| {
                Box::new(move |permit| publisher.publish(permit))
                    as Box<dyn FnOnce(ActionPermit) -> bool + Send>
            }),
        };
        operation.custom(Some(&self.keyboard_id), layout.bounds(), &mut control);
        // Preserve the existing keyboard focus traversal and all stock widget
        // operations. The bridge ignores unannotated text and controls.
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

#[cfg(test)]
#[path = "semantics/widget_tests.rs"]
mod widget_tests;

pub(crate) fn root<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(SemanticRootWidget {
        content: content.into(),
    })
}

struct SemanticRootWidget<'a, Message> {
    content: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for SemanticRootWidget<'_, Message> {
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
        let mut root = SemanticRoot {
            label: "CenteralSSH",
        };
        operation.custom(None, layout.bounds(), &mut root);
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
