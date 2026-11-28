//! Explicit main stock TextInput semantics. Private uncompiled integration draft.
#![forbid(unsafe_code)]
use super::super::{self as app, Message, Modal, Screen, State, Tab};
use super::{Accessibility, Broker, Publisher, Request, Target};
#[cfg(feature = "legacy-client-regressions")]
use app::features::ssh;
use app::features::{files, tunnels};
use iced::advanced::widget::operation::Operation;
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer, text};
use iced::widget::text_input::{self, TextInput, Value};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Task, Theme, Vector};
use iced_winit::accessibility::{
    ActionPermit, FieldAction, FieldSelection, FieldValue, MAX_FIELD_BYTES, OpaqueId, SemanticField,
};
use std::any::Any;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
type EditorState = text_input::State<<Renderer as text::Renderer>::Paragraph>;

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum FieldId {
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    SubnetPrefix(app::subnet_app::PublicationFieldTarget),
    Files(files::SemanticFieldTarget),
    Tunnels(tunnels::SemanticFieldTarget),
    #[cfg(feature = "legacy-client-regressions")]
    SshHosting(ssh::HostingSemanticFieldTarget),
    AppSearch,
    DeviceSearch,
    AccountSearch,
    PeerKey,
    PeerName,
    GroupName,
    TunnelName,
    TunnelHost,
    TunnelPort,
    DeviceName,
    EditedDeviceName(app::DeviceDetailsBinding),
    InviteCode,
    RestoreSeed,
}
impl FieldId {
    fn keyboard_id(&self) -> String {
        match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => return target.keyboard_id(),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(target) => return target.keyboard_id(),
            Self::Files(target) => return target.keyboard_id(),
            Self::Tunnels(target) => return target.keyboard_id(),
            Self::AppSearch => "apps-search",
            Self::DeviceSearch => "devices-search",
            Self::AccountSearch => "connection-requests-search",
            Self::PeerKey => "connect-key",
            Self::PeerName => "connect-name",
            Self::GroupName => "group-name",
            Self::TunnelName => "tunnel-name",
            Self::TunnelHost => "tunnel-host",
            Self::TunnelPort => "tunnel-port",
            Self::EditedDeviceName(binding) => return app::device_rename::field_id(binding),
            Self::DeviceName => "join-device-name",
            Self::InviteCode => "pairing-code",
            Self::RestoreSeed => "recovery-seed",
        }
        .to_owned()
    }
    fn label(&self) -> &'static str {
        match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => target.label(),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(_) => "Subnet prefix (IPv4 CIDR)",
            Self::Files(target) => target.label(),
            Self::Tunnels(target) => target.label(),
            Self::AppSearch => "Search apps",
            Self::DeviceSearch => "Search devices",
            Self::AccountSearch => "Search requests",
            Self::PeerKey => "Connection ID",
            Self::PeerName => "Your name · optional",
            Self::GroupName => "Group name · optional",
            Self::TunnelName => "Service name · optional",
            Self::TunnelHost => "Target host",
            Self::TunnelPort => "Port",
            Self::EditedDeviceName(_) => "Device name",
            Self::DeviceName => "Device name · optional",
            Self::InviteCode => "Pairing code or scanned QR payload",
            Self::RestoreSeed => "Recovery key",
        }
    }
    fn protected(&self) -> bool {
        matches!(self, Self::InviteCode | Self::RestoreSeed)
    }
    fn required(&self) -> bool {
        match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => target.required(),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(_) => true,
            Self::EditedDeviceName(_) => true,
            Self::Files(target) => target.required(),
            Self::Tunnels(target) => target.required(),
            _ => matches!(
                self,
                Self::PeerKey
                    | Self::TunnelHost
                    | Self::TunnelPort
                    | Self::InviteCode
                    | Self::RestoreSeed
            ),
        }
    }
    fn value<'a>(&self, s: &'a State) -> &'a str {
        match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => {
                ssh::hosting_semantic_field_value(&s.ssh, target).unwrap_or("")
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(target) => target.value(s),
            Self::Files(target) => files::semantic_field_value(&s.files, target).unwrap_or(""),
            Self::Tunnels(target) => {
                tunnels::semantic_field_value(&s.tunnels, target).unwrap_or("")
            }
            Self::AppSearch => &s.app_search,
            Self::DeviceSearch => &s.device_search,
            Self::AccountSearch => &s.account_search,
            Self::PeerKey => &s.peer_key_input,
            Self::PeerName => &s.peer_name_input,
            Self::GroupName => &s.group_name_input,
            Self::TunnelName => &s.tunnel_name_input,
            Self::TunnelHost => &s.tunnel_host_input,
            Self::TunnelPort => &s.tunnel_port_input,
            Self::EditedDeviceName(binding) => app::device_rename::value(s, binding).unwrap_or(""),
            Self::DeviceName => &s.device_name_input,
            Self::InviteCode => &s.invite_code_input,
            Self::RestoreSeed => &s.restore_seed_input,
        }
    }
    pub(in crate::app) fn enabled(&self, s: &State) -> bool {
        if s.closing_window.is_some()
            || s.logging_out
            || app::feature_cleanup_pending(s)
            || app::exit_release_pending(s)
        {
            return false;
        }
        match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => {
                super::ssh_live(s) && ssh::hosting_semantic_field_enabled(&s.ssh, target)
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(target) => target.enabled(s),
            Self::Files(target) => {
                matches!(s.screen, Screen::Dashboard)
                    && s.tab == Tab::Files
                    && s.files_pane == app::FilesPane::FolderSync
                    && s.modal.is_none()
                    && !s.navigation_open
                    && files::semantic_field_enabled(&s.files, target)
            }
            Self::Tunnels(target) => {
                matches!(s.screen, Screen::Dashboard)
                    && s.tab == Tab::Tunnels
                    && s.modal.is_none()
                    && !s.navigation_open
                    && tunnels::semantic_field_enabled(&s.tunnels, target)
            }
            Self::EditedDeviceName(binding) => app::device_rename::editing(s, binding),
            Self::AppSearch | Self::DeviceSearch => {
                matches!(s.screen, Screen::Dashboard)
                    && s.tab
                        == if *self == Self::DeviceSearch {
                            Tab::Overview
                        } else {
                            Tab::Apps
                        }
                    && !app::device_inspection::blocks_background(s)
                    && !s.navigation_open
                    && app::snapshot_contents_available(s)
            }
            Self::AccountSearch => {
                matches!(s.screen, Screen::Dashboard)
                    && s.tab == Tab::Account
                    && s.modal.is_none()
                    && !s.navigation_open
                    && app::snapshot_contents_available(s)
            }
            _ => {
                s.pending_operation.is_none()
                    && (matches!(s.screen, Screen::Dashboard)
                        || matches!(
                            self,
                            Self::DeviceName | Self::InviteCode | Self::RestoreSeed
                        ))
                    && matches!(
                        (self, s.modal.as_ref()),
                        (Self::PeerKey | Self::PeerName, Some(Modal::Connect))
                            | (Self::GroupName, Some(Modal::CreateGroup))
                            | (
                                Self::TunnelName | Self::TunnelHost | Self::TunnelPort,
                                Some(Modal::ExposeTunnel),
                            )
                            | (Self::DeviceName | Self::InviteCode, Some(Modal::JoinDevice))
                            | (Self::RestoreSeed, Some(Modal::RestoreAccount))
                    )
            }
        }
    }
    pub(super) fn resolve(self, s: &State, value: String) -> Option<Message> {
        if !self.enabled(s) || value.len() > MAX_FIELD_BYTES {
            return None;
        }
        // Match stock single-line TextInput paste/typing; never a TextEditor path.
        let value: String = value
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        Some(match self {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) => {
                return ssh::hosting_semantic_field_resolve(&s.ssh, target, value)
                    .map(Message::Ssh);
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::SubnetPrefix(target) => return target.resolve(s, value),
            Self::Files(target) => {
                return files::semantic_field_resolve(&s.files, target, value).map(Message::Files);
            }
            Self::Tunnels(target) => {
                return tunnels::semantic_field_resolve(&s.tunnels, target, value)
                    .map(Message::Tunnels);
            }
            Self::AppSearch => Message::AppSearchChanged(value),
            Self::DeviceSearch => Message::DeviceSearchChanged(value),
            Self::AccountSearch => Message::AccountSearchChanged(value),
            Self::PeerKey => Message::PeerKeyChanged(value),
            Self::PeerName => Message::PeerNameChanged(value),
            Self::GroupName => Message::GroupNameChanged(value),
            Self::TunnelName => Message::TunnelNameChanged(value),
            Self::TunnelHost => Message::TunnelHostChanged(value),
            Self::TunnelPort => Message::TunnelPortChanged(value),
            Self::EditedDeviceName(binding) => Message::EditedDeviceName(binding, value),
            Self::DeviceName => Message::DeviceNameChanged(value),
            Self::InviteCode => Message::InviteCodeChanged(value),
            Self::RestoreSeed => Message::RestoreSeedChanged(value),
        })
    }
}

/// App reducer integration invalidates its live semantic epoch on these ordinary
/// edit intents, without storing credentials or relying on a rendered frame.
pub(in crate::app) fn changes_field(message: &Message) -> bool {
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    if let Message::Subnets(message) = message {
        return app::subnet_app::publication_changes_field(message);
    }
    matches!(
        message,
        Message::AppSearchChanged(_)
            | Message::DeviceSearchChanged(_)
            | Message::ClearDeviceSearch
            | Message::AccountSearchChanged(_)
            | Message::PeerKeyChanged(_)
            | Message::PeerNameChanged(_)
            | Message::GroupNameChanged(_)
            | Message::TunnelNameChanged(_)
            | Message::TunnelHostChanged(_)
            | Message::TunnelPortChanged(_)
            | Message::DeviceNameChanged(_)
            | Message::EditedDeviceName(..)
            | Message::DeviceNameAction(..)
            | Message::InviteCodeChanged(_)
            | Message::RestoreSeedChanged(_)
    )
}

/// Opaque main owner; feature views already receive Accessibility for controls.
#[derive(Clone)]
pub(crate) struct FieldOwner {
    epoch: OpaqueId,
    publisher: Publisher,
}
pub(in crate::app) fn owner_for(owner: &Accessibility) -> FieldOwner {
    FieldOwner {
        epoch: owner.epoch,
        publisher: Publisher {
            broker: Arc::downgrade(&owner.broker),
            epoch: owner.epoch,
        },
    }
}
pub(crate) struct FieldDescription<'a> {
    pub keyboard_id: String,
    pub label: &'static str,
    pub value: &'a str,
    pub enabled: bool,
    pub required: bool,
    pub protected: bool,
    pub invalid: bool,
}
pub(crate) fn input<'a>(
    s: &'a State,
    id: FieldId,
    content: TextInput<'a, Message, Theme, Renderer>,
) -> Element<'a, Message> {
    let description = FieldDescription {
        keyboard_id: id.keyboard_id(),
        label: id.label(),
        value: id.value(s),
        enabled: id.enabled(s),
        required: id.required(),
        protected: id.protected(),
        invalid: matches!(&id, FieldId::EditedDeviceName(_) if app::device_rename::problem(id.value(s)).is_some()),
    };
    input_with(owner_for(&s.accessibility), id, description, content)
}
/// The child retains its exact feature message type. Only the typed semantic
/// callback uses the shared main broker; editor state is not hidden behind map.
pub(crate) fn input_with<'a, M: Clone + 'a>(
    owner: FieldOwner,
    id: FieldId,
    description: FieldDescription<'a>,
    content: TextInput<'a, M, Theme, Renderer>,
) -> Element<'a, M> {
    let protected = description.protected || id.protected();
    Element::new(Field {
        id,
        epoch: owner.epoch,
        enabled: description.enabled,
        value: description.value,
        publisher: owner.publisher,
        content: content.id(description.keyboard_id.clone()).into(),
        keyboard_id: description.keyboard_id,
        label: description.label,
        required: description.required,
        protected,
        invalid: description.invalid,
    })
}
struct Field<'a, M> {
    id: FieldId,
    epoch: OpaqueId,
    enabled: bool,
    value: &'a str,
    publisher: Publisher,
    content: Element<'a, M>,
    keyboard_id: String,
    label: &'static str,
    required: bool,
    protected: bool,
    invalid: bool,
}
struct FieldState {
    identity: OpaqueId,
    occurrence: OpaqueId,
    id: FieldId,
    epoch: OpaqueId,
    enabled: bool,
}
impl<M> Field<'_, M> {
    fn initial(&self) -> FieldState {
        FieldState {
            identity: OpaqueId::new(),
            occurrence: OpaqueId::new(),
            id: self.id.clone(),
            epoch: self.epoch,
            enabled: self.enabled,
        }
    }
    fn reconcile(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<FieldState>();
        if state.id != self.id {
            *state = self.initial();
        } else if state.epoch != self.epoch || state.enabled != self.enabled {
            state.epoch = self.epoch;
            state.enabled = self.enabled;
            state.occurrence = OpaqueId::new();
        }
    }
}

fn editor_selection(editor: &EditorState, value: &Value) -> FieldSelection {
    match editor.cursor().state(value) {
        text_input::cursor::State::Index(index) => FieldSelection {
            anchor: index,
            focus: index,
        },
        text_input::cursor::State::Selection { start, end } => FieldSelection {
            anchor: start,
            focus: end,
        },
    }
}
fn field_value(
    raw: &str,
    protected: bool,
    editor: &EditorState,
) -> (FieldValue, Option<FieldSelection>, bool) {
    if protected {
        return (FieldValue::Protected, None, false);
    }
    if raw.len() > MAX_FIELD_BYTES {
        let mut end = MAX_FIELD_BYTES;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        // Explicit labelled readable prefix, never a fabricated full value.
        return (
            FieldValue::Text {
                value: raw[..end].to_owned(),
                character_lengths: None,
            },
            None,
            true,
        );
    }
    let value = Value::new(raw);
    let lengths: Option<Vec<u8>> = (0..value.len())
        .map(|index| u8::try_from(value.select(index, index + 1).to_string().len()).ok())
        .collect();
    let selection = lengths.as_ref().map(|_| editor_selection(editor, &value));
    (
        FieldValue::Text {
            value: raw.to_owned(),
            character_lengths: lengths,
        },
        selection,
        false,
    )
}

/// Contains only normal visible text; protected fields never create this target.
#[derive(Clone)]
pub(crate) struct SelectionTarget {
    id: FieldId,
    identity: OpaqueId,
    occurrence: OpaqueId,
    expected_value: String,
    expected_selection: FieldSelection,
    desired: FieldSelection,
}
struct CurrentField {
    id: FieldId,
    identity: OpaqueId,
    occurrence: OpaqueId,
    epoch: OpaqueId,
    enabled: bool,
    value: String,
    selection: FieldSelection,
    requested: Option<FieldSelection>,
}
struct SelectCurrent {
    target: SelectionTarget,
    permit: ActionPermit,
    epoch: OpaqueId,
    broker: Weak<Broker>,
    applied: bool,
}
fn live_epoch(broker: &Weak<Broker>, epoch: OpaqueId) -> bool {
    broker.upgrade().is_some_and(|b| {
        b.alive.load(Ordering::Acquire)
            && b.current_epoch
                .lock()
                .is_ok_and(|current| *current == epoch)
    })
}
fn apply_selection(
    field: &mut CurrentField,
    target: &SelectionTarget,
    epoch: OpaqueId,
    live: impl FnOnce() -> bool,
    consume: impl FnOnce() -> bool,
) -> bool {
    if !field.enabled
        || field.epoch != epoch
        || field.id != target.id
        || field.identity != target.identity
        || field.occurrence != target.occurrence
        || field.value != target.expected_value
        || field.selection != target.expected_selection
        || !live()
    {
        return false;
    }
    let length = Value::new(&field.value).len();
    if target.desired.anchor > length || target.desired.focus > length || !consume() {
        return false;
    }
    field.requested = Some(target.desired);
    true
}
impl Operation for SelectCurrent {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        let Some(field) = state.downcast_mut::<CurrentField>() else {
            return;
        };
        if self.applied {
            return;
        }
        self.applied = apply_selection(
            field,
            &self.target,
            self.epoch,
            || live_epoch(&self.broker, self.epoch),
            || self.permit.consume(),
        );
    }
}
/// Separate selection branch: do not call Accessibility::accept first because
/// its permit must remain unconsumed until the final matching widget operation.
pub(in crate::app) fn selection_task(state: &State, request: Request) -> Task<Message> {
    let Target::SelectField(target) = request.target else {
        return Task::none();
    };
    if !target.id.enabled(state)
        || target.id.protected()
        || !live_epoch(&Arc::downgrade(&state.accessibility.broker), request.epoch)
    {
        return Task::none();
    }
    iced::advanced::widget::operate(SelectCurrent {
        target,
        permit: request.permit,
        epoch: request.epoch,
        broker: Arc::downgrade(&state.accessibility.broker),
        applied: false,
    })
    .discard()
}

impl<M> Widget<M, Theme, Renderer> for Field<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FieldState>()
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
        let owner = tree.state.downcast_ref::<FieldState>();
        let identity = owner.identity;
        let occurrence = owner.occurrence;
        let editor = tree.children[0].state.downcast_ref::<EditorState>();
        let focused = editor.is_focused();
        let (value, selection, windowed) = field_value(self.value, self.protected, editor);
        // This private operation gate sees current editor state and is never an
        // exported semantic node. Apply immediately after its final permit gate.
        if let Some(selection) = selection {
            let mut current = CurrentField {
                id: self.id.clone(),
                identity,
                occurrence,
                epoch: self.epoch,
                enabled: self.enabled,
                value: self.value.to_owned(),
                selection,
                requested: None,
            };
            operation.custom(
                Some(&Id::from(self.keyboard_id.clone())),
                layout.bounds(),
                &mut current,
            );
            if let Some(desired) = current.requested {
                tree.children[0]
                    .state
                    .downcast_mut::<EditorState>()
                    .select_range(desired.anchor, desired.focus);
            }
        }
        let publisher = self.publisher.clone();
        let id = self.id.clone();
        let expected_selection = selection;
        let expected_value = if !self.protected && !windowed {
            Some(self.value.to_owned())
        } else {
            None
        };
        let mut field = SemanticField {
            identity,
            occurrence,
            label: if windowed {
                format!(
                    "{}. Long value: readable prefix only; use keyboard for full editing",
                    self.label
                )
            } else {
                self.label.into()
            },
            enabled: self.enabled,
            read_only: windowed,
            required: self.required,
            invalid: self.invalid,
            focused,
            value,
            selection,
            edit: if self.enabled && !windowed {
                Some(Box::new(move |action, permit| match action {
                    FieldAction::SetValue(value) => {
                        publisher.publish(permit, Target::SetFieldValue(id, value))
                    }
                    FieldAction::SetSelection(desired) => {
                        let (Some(expected_value), Some(expected_selection)) =
                            (expected_value, expected_selection)
                        else {
                            return false;
                        };
                        publisher.publish(
                            permit,
                            Target::SelectField(SelectionTarget {
                                id,
                                identity,
                                occurrence,
                                expected_value,
                                expected_selection,
                                desired,
                            }),
                        )
                    }
                }))
            } else {
                None
            },
        };
        operation.custom(
            Some(&Id::from(self.keyboard_id.clone())),
            layout.bounds(),
            &mut field,
        );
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
        if let Event::Keyboard(iced::keyboard::Event::KeyPressed {
            text: Some(text), ..
        }) = event
            && text.chars().nth(1).is_some()
            && !text.chars().any(char::is_control)
        {
            // Dead-key fallback can deliver several characters in one key event.
            // Preserve stock shortcuts, then insert the complete text through the
            // same editor instead of its first-character-only KeyPressed path.
            let mut key = event.clone();
            if let Event::Keyboard(iced::keyboard::Event::KeyPressed { text, .. }) = &mut key {
                *text = None;
            }
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                &key,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            if !shell.is_event_captured() {
                let commit = Event::InputMethod(iced::advanced::input_method::Event::Commit(
                    text.to_string(),
                ));
                self.content.as_widget_mut().update(
                    &mut tree.children[0],
                    &commit,
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
            return;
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
#[path = "fields_tests.rs"]
mod tests;
