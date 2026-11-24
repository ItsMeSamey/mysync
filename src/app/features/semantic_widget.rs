//! Explicit wrappers for the actual SSH terminal, TextEditor and ordinary controls.
#![forbid(unsafe_code)]
use super::{
    command, command_selection,
    ssh_access::{Access, Action, Request, Scope},
    terminal::Terminal,
};
use iced::advanced::widget::{Id, Operation, Tree, operation::Focusable, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector};
use iced_winit::accessibility::{
    ControlRole, FieldAction, OpaqueId, SemanticControl, SemanticDocument, SemanticField,
    SemanticRoleControl,
};

#[cfg(test)]
use iced_winit::accessibility::DocumentViewport;

#[derive(Clone, Copy)]
pub enum CommandControl {
    Send,
    Blank,
    Finish,
}
pub enum Kind<'a> {
    Output {
        terminal: &'a Terminal,
        announcements: bool,
    },
    Editor {
        state: &'a command::State,
    },
    Command {
        action: CommandControl,
        revision: u64,
    },
    Announcements {
        paused: bool,
    },
}
struct Surface<'a, M> {
    id: String,
    scope: Scope,
    access: Access,
    enabled: bool,
    kind: Kind<'a>,
    content: Element<'a, M>,
}
struct Mount {
    id: String,
    scope: Scope,
    epoch: OpaqueId,
    enabled: bool,
    identity: OpaqueId,
    occurrence: OpaqueId,
}
pub fn wrap<'a, M: 'a>(
    content: Element<'a, M>,
    id: String,
    scope: Scope,
    access: Access,
    enabled: bool,
    kind: Kind<'a>,
) -> Element<'a, M> {
    Element::new(Surface {
        id,
        scope,
        access,
        enabled,
        kind,
        content,
    })
}
impl<M> Surface<'_, M> {
    fn initial(&self) -> Mount {
        Mount {
            id: self.id.clone(),
            scope: self.scope,
            epoch: self.access.epoch,
            enabled: self.enabled,
            identity: OpaqueId::new(),
            occurrence: OpaqueId::new(),
        }
    }
    fn reconcile(&self, tree: &mut Tree) {
        let mount = tree.state.downcast_mut::<Mount>();
        if mount.id != self.id {
            *mount = self.initial();
        } else if mount.scope != self.scope
            || mount.epoch != self.access.epoch
            || mount.enabled != self.enabled
        {
            mount.scope = self.scope;
            mount.epoch = self.access.epoch;
            mount.enabled = self.enabled;
            mount.occurrence = OpaqueId::new();
        }
    }
}
struct FocusProbe {
    id: Id,
    focused: bool,
}
impl Operation for FocusProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if id == Some(&self.id) {
            self.focused = state.is_focused();
        }
    }
}
impl<M> Widget<M, Theme, Renderer> for Surface<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Mount>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(self.initial())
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
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.reconcile(tree);
        let mount = tree.state.downcast_ref::<Mount>();
        let (identity, occurrence) = (mount.identity, mount.occurrence);
        let id = Id::from(self.id.clone());
        let mut focus = FocusProbe {
            id: id.clone(),
            focused: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut focus);
        let scope = self.scope;
        let publish = self.access.publish.clone();
        match &self.kind {
            Kind::Output {
                terminal,
                announcements,
            } => {
                let revision = terminal.semantic_revision();
                let viewport = super::terminal_access::viewport(terminal);
                let mut document = SemanticDocument {
                    identity,
                    occurrence,
                    label: "SSH terminal output · visible viewport".into(),
                    enabled: self.enabled,
                    focused: focus.focused,
                    viewport,
                    announcements: *announcements,
                    act: if self.enabled {
                        revision.map(|revision| {
                            Box::new(move |action, permit| {
                                publish(
                                    Request {
                                        scope,
                                        action: Action::Document { revision, action },
                                    },
                                    permit,
                                )
                            }) as _
                        })
                    } else {
                        None
                    },
                };
                operation.custom(Some(&id), layout.bounds(), &mut document);
            }
            Kind::Editor { state } => {
                // Read the actual Content during this operation, after current widget layout.
                let Some(snapshot) = command::access::snapshot(state) else {
                    self.content.as_widget_mut().operate(
                        &mut tree.children[0],
                        layout,
                        renderer,
                        operation,
                    );
                    return;
                };
                let mut current = command_selection::CurrentEditor {
                    scope,
                    app_epoch: self.access.epoch,
                    identity,
                    occurrence,
                    enabled: self.enabled,
                    snapshot: snapshot.clone(),
                };
                operation.custom(Some(&id), layout.bounds(), &mut current);
                let expected = snapshot.clone();
                let app_epoch = self.access.epoch;
                let mut field = SemanticField {
                    identity,
                    occurrence,
                    label: "Command draft · local multiline input".into(),
                    enabled: self.enabled,
                    read_only: !self.enabled,
                    required: false,
                    invalid: false,
                    focused: focus.focused,
                    value: snapshot.value.clone(),
                    selection: snapshot.selection,
                    edit: self.enabled.then(|| {
                        Box::new(move |action, permit| {
                            let action = match action {
                                FieldAction::SetValue(value) => Action::ReplaceDraft {
                                    revision: expected.revision,
                                    cursor: expected.cursor,
                                    value,
                                },
                                FieldAction::SetSelection(desired) => {
                                    Action::SelectDraft(command_selection::SelectionTarget {
                                        scope,
                                        app_epoch,
                                        identity,
                                        occurrence,
                                        expected,
                                        desired,
                                    })
                                }
                            };
                            publish(Request { scope, action }, permit)
                        }) as _
                    }),
                };
                operation.custom(Some(&id), layout.bounds(), &mut field);
            }
            Kind::Command { action, revision } => {
                let revision = *revision;
                let (label, action) = match action {
                    CommandControl::Send => ("Send command", Action::SendDraft { revision }),
                    CommandControl::Blank => ("Send blank line", Action::BlankLine { revision }),
                    CommandControl::Finish => ("Finish input", Action::FinishInput { revision }),
                };
                let mut control = SemanticControl {
                    identity,
                    occurrence,
                    label: label.into(),
                    enabled: self.enabled,
                    focused: focus.focused,
                    activate: self.enabled.then(|| {
                        Box::new(move |permit| publish(Request { scope, action }, permit)) as _
                    }),
                };
                operation.custom(Some(&id), layout.bounds(), &mut control);
            }
            Kind::Announcements { paused } => {
                let paused = *paused;
                let mut control = SemanticRoleControl {
                    control: SemanticControl {
                        identity,
                        occurrence,
                        label: "Announce terminal output".into(),
                        enabled: self.enabled,
                        focused: focus.focused,
                        activate: self.enabled.then(|| {
                            Box::new(move |permit| {
                                publish(
                                    Request {
                                        scope,
                                        action: Action::SetAnnouncements { paused: !paused },
                                    },
                                    permit,
                                )
                            }) as _
                        }),
                    },
                    role: ControlRole::Switch,
                    selected: None,
                    toggled: Some(!paused),
                    expanded: None,
                };
                operation.custom(Some(&id), layout.bounds(), &mut control);
            }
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
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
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
        renderer: &mut Renderer,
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
        renderer: &Renderer,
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
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, M, Theme, Renderer>> {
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
#[path = "semantic_widget_tests.rs"]
mod tests;
