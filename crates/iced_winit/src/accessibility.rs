//! Explicit native semantics shared by annotated desktop applications.
//!
//! Only explicit widgets are exported; rendered text is never harvested.
//! Native qualification and each application's coverage remain separate.
//! Offscreen form controls remain discoverable and can be revealed without activation.
#![forbid(unsafe_code)]

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::core::widget::{Id, Operation, operation};
use crate::core::{Rectangle, Vector};
use crate::runtime::user_interface::UserInterface;
use accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, Affine, DeactivationHandler, Node,
    NodeId, Rect, Role, TreeId, TreeInfo, TreeUpdate,
};
use accesskit_winit::Adapter;
#[path = "accessibility/document.rs"]
mod document;
pub use document::{
    DocumentAction, DocumentCell, DocumentLine, DocumentPosition, DocumentSide, DocumentViewport,
    SemanticDocument,
};
use document::{MAX_DOCUMENT_ROWS, document_action, document_nodes, valid_document};

/// Process-local identity with no user data encoded in its value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpaqueId(u64);

impl OpaqueId {
    /// Allocates an identity that is never reused during this process.
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // try_update requires Rust 1.95; retain fetch_update for the Rust 1.91 MSRV.
        #[allow(deprecated)]
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("accessibility identity space exhausted");
        Self(id)
    }
}

impl Default for OpaqueId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OpaqueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OpaqueId(..)")
    }
}

/// Explicit application name supplied by the root widget during `Widget::operate`.
///
/// This marker names the application, not its current document, account or window
/// title. Emit exactly one marker per window. No rendered text is inferred.
#[derive(Clone, Copy, Debug)]
pub struct SemanticRoot {
    /// Static application name, for example "Centeral" or "CenteralSSH".
    pub label: &'static str,
}

const GENERIC_ROOT_LABEL: &str = "Application";

fn root_node(label: &str) -> Node {
    let mut node = Node::new(Role::Window);
    node.set_label(label);
    node
}

/// An explicit local semantic container. Begin/end markers bracket the exact
/// child operation traversal; unrelated rendered text is never collected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GroupRole {
    /// A generic labelled collection of related semantic children.
    Group,
    /// A collection of controls used to navigate the application.
    Navigation,
    /// A collection of tab controls that select related views.
    TabList,
    /// A collection of semantic list items.
    List,
    /// A collection of mutually exclusive radio choices.
    RadioGroup,
    /// A dialog containing its own explicitly annotated content and controls.
    Dialog,
    /// A collection of related action controls.
    Toolbar,
    /// A labelled region of the application content.
    Region,
}

/// Begins an explicit semantic group for the following child operation traversal.
pub struct SemanticGroup {
    /// Stable process-local identity of this group, also used by its end marker.
    pub identity: OpaqueId,
    /// Semantic purpose of the grouped children.
    pub role: GroupRole,
    /// Explicit accessible group name; supply only deliberately public UI text.
    pub label: String,
}
/// Ends the semantic group with the matching identity after its children are visited.
pub struct SemanticGroupEnd {
    /// Identity of the matching `SemanticGroup` begin marker.
    pub identity: OpaqueId,
}

#[derive(Clone, PartialEq)]
struct GroupDescription {
    identity: OpaqueId,
    parent: Option<OpaqueId>,
    order: usize,
    role: GroupRole,
    label: String,
    bounds: Rectangle,
}

fn group_role(role: GroupRole) -> Role {
    match role {
        GroupRole::Group => Role::Group,
        GroupRole::Navigation => Role::Navigation,
        GroupRole::TabList => Role::TabList,
        GroupRole::List => Role::List,
        GroupRole::RadioGroup => Role::RadioGroup,
        GroupRole::Dialog => Role::Dialog,
        GroupRole::Toolbar => Role::Toolbar,
        GroupRole::Region => Role::Region,
    }
}

/// Explicit normal visible text. Never use this marker for credentials,
/// recovery keys, pairing payloads or text harvested from unannotated widgets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextRole {
    /// A short name or descriptive label.
    Label,
    /// A heading introducing a section of content.
    Heading,
    /// A paragraph of normal explanatory text.
    Paragraph,
    /// A status or feedback message.
    Status,
}
/// Explicit public text supplied during widget operation, without rendered-text harvesting.
pub struct SemanticText {
    /// Stable process-local identity of the annotated text widget.
    pub identity: OpaqueId,
    /// Current mount or admission occurrence, changed when its owning context changes.
    pub occurrence: OpaqueId,
    /// Semantic purpose of this text.
    pub role: TextRole,
    /// Normal UI text deliberately selected by the application for accessibility exposure.
    pub value: String,
    /// Whether changes should be announced politely instead of remaining a silent text node.
    pub announce: bool,
}

/// One temporary description of a currently mounted explicit button.
///
/// Construct this only inside Widget::operate, pass it to Operation::custom,
/// and immediately drop it. The native tree never retains the callback.
pub struct SemanticControl {
    /// Stable identity owned by the explicitly opted-in app control.
    pub identity: OpaqueId,
    /// Current mount/admission occurrence, rotated when its app context changes.
    pub occurrence: OpaqueId,
    /// Explicit non-sensitive accessible name; never infer it from arbitrary UI text.
    pub label: String,
    /// Whether the current app state permits this control to be activated.
    pub enabled: bool,
    /// Current internal keyboard focus, obtained from the wrapped control.
    pub focused: bool,
    /// Temporary bounded publisher. Its receiver must consume the permit and
    /// recheck its own live admission before performing the ordinary app action.
    pub activate: Option<Box<dyn FnOnce(ActionPermit) -> bool + Send>>,
}

/// An explicit role for a control. The original SemanticControl remains a button.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlRole {
    /// A control that invokes an ordinary application action.
    Button,
    /// A control that follows a link.
    Link,
    /// A control that selects a view in a tab list.
    Tab,
    /// An actionable item in a semantic list.
    ListItem,
    /// One choice in a mutually exclusive radio group.
    RadioButton,
    /// An independently checked or unchecked choice.
    CheckBox,
    /// An on/off setting.
    Switch,
}

/// Explicit metadata for a selected/toggled control; no labels are harvested.
pub struct SemanticRoleControl {
    /// Current control identity, label, admission, focus, and temporary action publisher.
    pub control: SemanticControl,
    /// Explicit role used instead of the default button role.
    pub role: ControlRole,
    /// Current selection state, or `None` when selection does not apply.
    pub selected: Option<bool>,
    /// Current checked/on state, or `None` when toggling does not apply.
    pub toggled: Option<bool>,
    /// Current disclosure state, or `None` when expansion does not apply.
    pub expanded: Option<bool>,
}

/// Largest accepted field value or replacement payload in UTF-8 bytes.
pub const MAX_FIELD_BYTES: usize = 65_536;

/// Explicitly classified value. Protected never contains the credential itself.
#[derive(Clone, PartialEq)]
pub enum FieldValue {
    /// A deliberately public normal field value with optional editor-unit mapping.
    Text {
        /// Current public UTF-8 text, bounded by `MAX_FIELD_BYTES`.
        value: String,
        /// Exact editor units in UTF-8 bytes. None keeps the value readable but
        /// omits selection when a unit cannot fit in AccessKit's u8 lengths.
        character_lengths: Option<Vec<u8>>,
    },
    /// A protected field whose value, length, and selection are not exported.
    Protected,
}

impl fmt::Debug for FieldValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FieldValue(..)")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
/// A selection whose endpoints are boundaries in the field's explicit editor units.
pub struct FieldSelection {
    /// Fixed endpoint, indexed by `FieldValue::Text::character_lengths`, not UTF-8 bytes.
    pub anchor: usize,
    /// Moving endpoint in the same editor units; equal endpoints describe a caret.
    pub focus: usize,
}

/// Transient ordinary editing request. Never place its payload in logs/snapshots.
pub enum FieldAction {
    /// Replace the field value through the application's ordinary bounded edit path.
    SetValue(String),
    /// Request a selection in the current normal field's explicit editor units.
    SetSelection(FieldSelection),
}

impl fmt::Debug for FieldAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FieldAction(..)")
    }
}

/// Temporary field description, constructed only during Widget::operate.
/// The callback must consume its permit and recheck the actual live editor gate.
pub struct SemanticField {
    /// Stable process-local identity of the explicitly annotated field.
    pub identity: OpaqueId,
    /// Current mount or admission occurrence, rotated when the owning context changes.
    pub occurrence: OpaqueId,
    /// Explicit non-sensitive accessible name for the field.
    pub label: String,
    /// Whether the current application state permits interaction with this field.
    pub enabled: bool,
    /// Whether the exposed value is readable but not editable.
    pub read_only: bool,
    /// Whether the ordinary form requires a value for this field.
    pub required: bool,
    /// Whether the application's current field validation marks this value invalid.
    pub invalid: bool,
    /// Current keyboard focus obtained from the actual wrapped editor.
    pub focused: bool,
    /// Explicit public or protected value classification; never infer it from widget text.
    pub value: FieldValue,
    /// Indices in Text.character_lengths. Must be None for Protected.
    pub selection: Option<FieldSelection>,
    /// Temporary edit publisher; its receiver must recheck the live editor and consume
    /// its permit immediately before the admitted ordinary edit or selection mutation.
    pub edit: Option<Box<dyn FnOnce(FieldAction, ActionPermit) -> bool + Send>>,
}

#[derive(Clone, PartialEq)]
enum SemanticKind {
    Text {
        role: TextRole,
        announce: bool,
    },
    Document {
        viewport: DocumentViewport,
        announcements: bool,
        has_handler: bool,
    },
    Control {
        role: ControlRole,
        selected: Option<bool>,
        toggled: Option<bool>,
        expanded: Option<bool>,
    },
    Field {
        value: FieldValue,
        selection: Option<FieldSelection>,
        read_only: bool,
        required: bool,
        invalid: bool,
        has_editor: bool,
    },
}

impl SemanticKind {
    fn button() -> Self {
        Self::Control {
            role: ControlRole::Button,
            selected: None,
            toggled: None,
            expanded: None,
        }
    }
}

fn valid_field(value: &FieldValue, selection: Option<FieldSelection>) -> bool {
    match value {
        FieldValue::Protected => selection.is_none(),
        FieldValue::Text {
            value,
            character_lengths,
        } => {
            if value.len() > MAX_FIELD_BYTES {
                return false;
            }
            let Some(character_lengths) = character_lengths else {
                return selection.is_none();
            };
            if character_lengths.len() > MAX_FIELD_BYTES {
                return false;
            }
            let mut end = 0;
            for &length in character_lengths {
                if length == 0 {
                    return false;
                }
                end += usize::from(length);
                if end > value.len() || !value.is_char_boundary(end) {
                    return false;
                }
            }
            end == value.len()
                && selection.is_none_or(|s| {
                    s.anchor <= character_lengths.len() && s.focus <= character_lengths.len()
                })
        }
    }
}

fn valid_request_shape(request: &ActionRequest) -> bool {
    match (&request.action, &request.data) {
        (
            Action::Click
            | Action::Focus
            | Action::ScrollIntoView
            | Action::ScrollUp
            | Action::ScrollDown,
            None,
        ) => true,
        (Action::SetValue, Some(accesskit::ActionData::Value(value))) => {
            value.len() <= MAX_FIELD_BYTES
        }
        (Action::SetTextSelection, Some(accesskit::ActionData::SetTextSelection(_))) => true,
        _ => false,
    }
}

fn field_action(
    description: &Description,
    action: Action,
    data: Option<&accesskit::ActionData>,
    text_node: NodeId,
) -> Option<FieldAction> {
    let SemanticKind::Field {
        value,
        read_only,
        has_editor,
        ..
    } = &description.kind
    else {
        return None;
    };
    if !description.enabled || !has_editor {
        return None;
    }
    match (action, data) {
        (Action::SetValue, Some(accesskit::ActionData::Value(value)))
            if !read_only && value.len() <= MAX_FIELD_BYTES =>
        {
            Some(FieldAction::SetValue(value.to_string()))
        }
        (Action::SetTextSelection, Some(accesskit::ActionData::SetTextSelection(selection))) => {
            let FieldValue::Text {
                character_lengths: Some(character_lengths),
                ..
            } = value
            else {
                return None;
            };
            if selection.anchor.node != text_node
                || selection.focus.node != text_node
                || selection.anchor.character_index > character_lengths.len()
                || selection.focus.character_index > character_lengths.len()
            {
                return None;
            }
            Some(FieldAction::SetSelection(FieldSelection {
                anchor: selection.anchor.character_index,
                focus: selection.focus.character_index,
            }))
        }
        _ => None,
    }
}

fn add_reveal_action(node: &mut Node, description: &Description) {
    if !description.reveal.is_empty() {
        node.add_action(Action::ScrollIntoView);
    }
}

fn semantic_nodes(description: &Description, text_id: NodeId) -> (Node, Option<Node>) {
    match &description.kind {
        SemanticKind::Document { .. } => (Node::new(Role::Terminal), None),
        SemanticKind::Text { role, announce } => {
            let mut node = Node::new(match role {
                TextRole::Label => Role::Label,
                TextRole::Heading => Role::Heading,
                TextRole::Paragraph => Role::Paragraph,
                TextRole::Status => Role::Status,
            });
            node.set_value(description.label.clone());
            // AccessKit derives a Label's accessible name from its value, but
            // AT-SPI requires an explicit label for the other text roles.
            if *role != TextRole::Label {
                node.set_label(description.label.clone());
            }
            node.set_live(if *announce {
                accesskit::Live::Polite
            } else {
                accesskit::Live::Off
            });
            (node, None)
        }
        SemanticKind::Control {
            role,
            selected,
            toggled,
            expanded,
        } => {
            let role = match role {
                ControlRole::Button => Role::Button,
                ControlRole::Link => Role::Link,
                ControlRole::Tab => Role::Tab,
                ControlRole::ListItem => Role::ListItem,
                ControlRole::RadioButton => Role::RadioButton,
                ControlRole::CheckBox => Role::CheckBox,
                ControlRole::Switch => Role::Switch,
            };
            let mut node = Node::new(role);
            if let Some(selected) = selected {
                node.set_selected(*selected);
            }
            if let Some(expanded) = expanded {
                node.set_expanded(*expanded);
            }
            if let Some(toggled) = toggled {
                node.set_toggled(accesskit::Toggled::from(*toggled));
            }
            if description.enabled {
                node.add_action(Action::Focus);
                if description.visible {
                    node.add_action(Action::Click);
                }
            }
            (node, None)
        }
        SemanticKind::Field {
            value,
            selection,
            read_only,
            required,
            invalid,
            has_editor,
        } => {
            let mut node = Node::new(if matches!(value, FieldValue::Protected) {
                Role::PasswordInput
            } else {
                Role::TextInput
            });
            if *read_only {
                node.set_read_only();
            }
            if *required {
                node.set_required();
            }
            if *invalid {
                node.set_invalid(accesskit::Invalid::True);
            }
            if description.enabled {
                node.add_action(Action::Focus);
                if description.visible && *has_editor && !read_only {
                    node.add_action(Action::SetValue);
                }
            }
            let text = if let FieldValue::Text {
                value,
                character_lengths,
            } = value
            {
                node.set_value(value.clone());
                if let Some(character_lengths) = character_lengths {
                    node.set_children(vec![text_id]);
                    let mut text = Node::new(Role::TextRun);
                    text.set_value(value.clone());
                    text.set_character_lengths(character_lengths.clone());
                    if let Some(selection) = selection {
                        node.set_text_selection(accesskit::TextSelection {
                            anchor: accesskit::TextPosition {
                                node: text_id,
                                character_index: selection.anchor,
                            },
                            focus: accesskit::TextPosition {
                                node: text_id,
                                character_index: selection.focus,
                            },
                        });
                    }
                    if description.enabled && description.visible && *has_editor {
                        node.add_action(Action::SetTextSelection);
                    }
                    Some(text)
                } else {
                    None
                }
            } else {
                None
            };
            (node, text)
        }
    }
}

/// A single queued action's revocable admission; it contains no user payload.
#[derive(Clone)]
pub struct ActionPermit {
    window: Weak<Shared>,
    epoch: u64,
    node: Weak<()>,
    consumed: Arc<AtomicBool>,
}

impl ActionPermit {
    /// Consumes this admission once. The reducer must also check its live gate.
    pub fn consume(&self) -> bool {
        if self.consumed.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.window.upgrade().is_some_and(|window| {
            window.alive.load(Ordering::Acquire)
                && window.active.load(Ordering::Acquire)
                && window.epoch.load(Ordering::Acquire) == self.epoch
                && self.node.upgrade().is_some()
        })
    }
}

impl fmt::Debug for ActionPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ActionPermit(..)")
    }
}

pub(crate) struct BridgeEvent {
    window: OpaqueId,
    node_lease: Weak<()>,
    epoch: u64,
    request: ActionRequest,
}

impl fmt::Debug for BridgeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BridgeEvent(..)")
    }
}

struct Inbox {
    events: VecDeque<BridgeEvent>,
    accepting: bool,
    wake_pending: bool,
    acknowledged: bool,
    remaining: usize,
}

#[derive(Clone)]
pub(crate) struct Sender {
    inbox: Weak<Mutex<Inbox>>,
    wake: Arc<dyn Fn(Wake) + Send + Sync>,
}

pub(crate) struct Receiver(Arc<Mutex<Inbox>>, Arc<dyn Fn(Wake) + Send + Sync>);

// Sent through the existing Action::Widget route. It cannot mutate widgets:
// only finish acknowledges this exact inbox-owned wake, even with zero windows.
pub(crate) struct Wake {
    inbox: Weak<Mutex<Inbox>>,
}

impl Operation for Wake {
    fn traverse(&mut self, _: &mut dyn FnMut(&mut dyn Operation)) {}

    fn finish(&self) -> operation::Outcome<()> {
        if let Some(inbox) = self.inbox.upgrade() {
            let mut inbox = inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inbox.accepting && inbox.wake_pending && !inbox.acknowledged {
                inbox.acknowledged = true;
                inbox.remaining = 8;
            }
        }
        operation::Outcome::None
    }
}

pub(crate) fn channel(wake: impl Fn(Wake) + Send + Sync + 'static) -> (Sender, Receiver) {
    let inbox = Arc::new(Mutex::new(Inbox {
        events: VecDeque::new(),
        accepting: true,
        wake_pending: false,
        acknowledged: false,
        remaining: 0,
    }));
    let wake: Arc<dyn Fn(Wake) + Send + Sync> = Arc::new(wake);
    (
        Sender {
            inbox: Arc::downgrade(&inbox),
            wake: wake.clone(),
        },
        Receiver(inbox, wake),
    )
}

impl Sender {
    fn send(&self, event: Option<BridgeEvent>) {
        let Some(inbox) = self.inbox.upgrade() else {
            return;
        };
        let notify = {
            let mut inbox = inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inbox.accepting {
                return;
            }
            if let Some(event) = event {
                // A full queue rejects the new request; it never replays it later.
                if inbox.events.len() == 32 {
                    return;
                }
                inbox.events.push_back(event);
            }
            !std::mem::replace(&mut inbox.wake_pending, true)
        };
        if notify {
            (self.wake)(Wake {
                inbox: Arc::downgrade(&inbox),
            });
        }
    }
}

impl Receiver {
    // Preserve the runner's ordinary AboutToWait input boundary. Keeping this
    // admission alongside pop allows unit tests to verify that blocked calls
    // consume neither queued requests nor the current acknowledged budget.
    pub(crate) fn pop_when_idle<E, M>(&self, events: &[E], messages: &[M]) -> Option<BridgeEvent> {
        if !events.is_empty() || !messages.is_empty() {
            return None;
        }
        self.pop()
    }

    pub(crate) fn pop(&self) -> Option<BridgeEvent> {
        let (result, notify) = {
            let mut inbox = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inbox.acknowledged || inbox.remaining == 0 {
                return None;
            }
            let result = inbox.events.pop_front();
            if result.is_some() {
                inbox.remaining -= 1;
            }
            let mut notify = false;
            if inbox.events.is_empty() || inbox.remaining == 0 {
                // The matching raw wake was acknowledged before this batch.
                // A new batch cannot run until a new outer-loop wake is delivered.
                inbox.wake_pending = false;
                inbox.acknowledged = false;
                inbox.remaining = 0;
                if !inbox.events.is_empty() {
                    inbox.wake_pending = true;
                    notify = true;
                }
            }
            (result, notify)
        };
        if notify {
            (self.1)(Wake {
                inbox: Arc::downgrade(&self.0),
            });
        }
        result
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut inbox = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inbox.accepting = false;
        inbox.acknowledged = false;
        inbox.remaining = 0;
        inbox.events.clear();
    }
}

struct Shared {
    alive: AtomicBool,
    active: AtomicBool,
    epoch: AtomicU64,
    node_leases: Mutex<HashMap<NodeId, Weak<()>>>,
    needs_update: AtomicBool,
    snapshot: Mutex<TreeUpdate>,
}

#[derive(Clone)]
struct Handler {
    window: OpaqueId,
    shared: Arc<Shared>,
    sender: Sender,
}

impl ActivationHandler for Handler {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        if !self.shared.alive.load(Ordering::Acquire) {
            return None;
        }
        self.shared.active.store(true, Ordering::Release);
        self.shared.needs_update.store(true, Ordering::Release);
        self.sender.send(None);
        Some(
            self.shared
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }
}

impl ActionHandler for Handler {
    fn do_action(&mut self, request: ActionRequest) {
        self.enqueue_action(request, || {});
    }
}

impl Handler {
    // The no-op production checkpoint permits deterministic protocol interleaving
    // tests without a native adapter or timing-dependent thread test.
    fn enqueue_action(&mut self, request: ActionRequest, after_admission: impl FnOnce()) {
        // Capture BEFORE active/admission checks and any map lock. Deactivation
        // after this point must not relabel an old request with a later epoch.
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        if !self.shared.alive.load(Ordering::Acquire)
            || !self.shared.active.load(Ordering::Acquire)
            || request.target_tree != TreeId::ROOT
            || !valid_request_shape(&request)
        {
            return;
        }
        after_admission();
        // Capture only this currently published node's lease. An unrelated
        // status/clock update must not cancel an already queued Stop action.
        // Changed, hidden, disabled or replaced targets still retire their lease.
        let Some(node_lease) = self
            .shared
            .node_leases
            .lock()
            .ok()
            .and_then(|leases| leases.get(&request.target_node).cloned())
        else {
            return;
        };
        self.sender.send(Some(BridgeEvent {
            window: self.window,
            node_lease,
            epoch,
            request,
        }));
    }
}

impl DeactivationHandler for Handler {
    fn deactivate_accessibility(&mut self) {
        self.shared.active.store(false, Ordering::Release);
        let _ = self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        self.sender.send(None);
    }
}

#[derive(Clone, PartialEq)]
struct Description {
    parent: Option<OpaqueId>,
    order: usize,
    kind: SemanticKind,
    key: (OpaqueId, OpaqueId),
    label: String,
    enabled: bool,
    focused: bool,
    bounds: Rectangle,
    visible: bool,
    reveal: Vec<(usize, f32)>,
}

struct Record {
    id: NodeId,
    text_id: NodeId,
    document_ids: Vec<NodeId>,
    description: Description,
    lease: Arc<()>,
}

struct Dispatch {
    description: Description,
    action: Action,
    data: Option<accesskit::ActionData>,
    text_node: NodeId,
    document_ids: Vec<NodeId>,
    permit: ActionPermit,
}

// Same start-anchored vertical form contract and inner-to-outer calculation as
// the shared keyboard reveal path. Do not change keyboard.rs or infer reverse/
// horizontal scroll semantics. A reveal never activates or edits its target.
#[derive(Clone)]
struct RevealFrame {
    index: usize,
    bounds: Rectangle,
    content: Rectangle,
    translation: Vector,
}
fn finite_bounds(bounds: Rectangle) -> bool {
    bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
}
fn reveal_moves(mut bounds: Rectangle, ancestors: &[RevealFrame]) -> Vec<(usize, f32)> {
    let mut moves = Vec::new();
    for frame in ancestors.iter().rev() {
        if !finite_bounds(frame.bounds)
            || !finite_bounds(frame.content)
            || !frame.translation.y.is_finite()
        {
            return Vec::new();
        }
        bounds.y -= frame.translation.y;
        let margin = 4.0_f32.min(frame.bounds.height / 4.0);
        let top = frame.bounds.y + margin;
        let bottom = frame.bounds.y + frame.bounds.height - margin;
        let delta = if bounds.height > bottom - top || bounds.y < top {
            bounds.y - top
        } else if bounds.y + bounds.height > bottom {
            bounds.y + bounds.height - bottom
        } else {
            0.0
        };
        let next = (frame.translation.y + delta)
            .clamp(0.0, (frame.content.height - frame.bounds.height).max(0.0));
        bounds.y -= next - frame.translation.y;
        if (next - frame.translation.y).abs() > f32::EPSILON {
            moves.push((frame.index, next));
        }
    }
    moves
}
struct RevealScroll {
    moves: Vec<(usize, f32)>,
    index: usize,
}
impl Operation for RevealScroll {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if let Some((_, y)) = self.moves.iter().find(|(index, _)| *index == self.index) {
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(*y),
            });
        }
        self.index += 1;
    }
}

struct Walk {
    clip: Option<Rectangle>,
    offset: Vector,
    pending_scroll: Option<RevealFrame>,
    scroll_index: usize,
    scroll_ancestors: Vec<RevealFrame>,
    reveal: Option<(Vec<(usize, f32)>, ActionPermit)>,
    focus_moves: Vec<(usize, f32)>,
    descriptions: Vec<Description>,
    root_labels: Vec<&'static str>,
    groups: Vec<GroupDescription>,
    group_stack: Vec<OpaqueId>,
    invalid_groups: bool,
    dispatch: Option<Dispatch>,
    focus: Option<(Id, ActionPermit)>,
    invoked: bool,
}

fn translated(rect: Rectangle, offset: Vector) -> Rectangle {
    Rectangle {
        x: rect.x - offset.x,
        y: rect.y - offset.y,
        ..rect
    }
}

fn intersection(a: Rectangle, b: Rectangle) -> Option<Rectangle> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    (x.is_finite()
        && y.is_finite()
        && right.is_finite()
        && bottom.is_finite()
        && right > x
        && bottom > y)
        .then_some(Rectangle {
            x,
            y,
            width: right - x,
            height: bottom - y,
        })
}

impl Walk {
    fn root_label(&self) -> &'static str {
        match self.root_labels.as_slice() {
            [label] if !label.trim().is_empty() => label,
            _ => GENERIC_ROOT_LABEL,
        }
    }

    fn new(viewport: Rectangle) -> Self {
        Self {
            clip: Some(viewport),
            offset: Vector::ZERO,
            pending_scroll: None,
            scroll_index: 0,
            scroll_ancestors: Vec::new(),
            reveal: None,
            focus_moves: Vec::new(),
            descriptions: Vec::new(),
            root_labels: Vec::new(),
            groups: Vec::new(),
            group_stack: Vec::new(),
            invalid_groups: false,
            dispatch: None,
            focus: None,
            invoked: false,
        }
    }
}

impl Operation for Walk {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let previous = (self.clip, self.offset);
        let entered = self.pending_scroll.take();
        if let Some(frame) = &entered {
            self.clip = self
                .clip
                .and_then(|clip| intersection(clip, translated(frame.bounds, self.offset)));
            self.offset += frame.translation;
            self.scroll_ancestors.push(frame.clone());
        }
        operate(self);
        if entered.is_some() {
            let _ = self.scroll_ancestors.pop();
        }
        (self.clip, self.offset) = previous;
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.pending_scroll = Some(RevealFrame {
            index: self.scroll_index,
            bounds,
            content,
            translation,
        });
        self.scroll_index += 1;
    }

    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(root) = state.downcast_ref::<SemanticRoot>() {
            // Root identity is supplied by the enclosing application widget,
            // independent of clipping applied to individual child controls.
            self.root_labels.push(root.label);
            return;
        }
        if let Some(group) = state.downcast_ref::<SemanticGroup>() {
            self.groups.push(GroupDescription {
                identity: group.identity,
                parent: self.group_stack.last().copied(),
                order: self.groups.len() + self.descriptions.len(),
                role: group.role,
                label: group.label.clone(),
                bounds: translated(bounds, self.offset),
            });
            self.group_stack.push(group.identity);
            return;
        }
        if let Some(end) = state.downcast_ref::<SemanticGroupEnd>() {
            if self.group_stack.pop() != Some(end.identity) {
                self.invalid_groups = true;
            }
            return;
        }
        if let Some(text) = state.downcast_ref::<SemanticText>() {
            if !finite_bounds(bounds) {
                return;
            }
            let reveal = reveal_moves(bounds, &self.scroll_ancestors);
            let bounds = translated(bounds, self.offset);
            let visible = self
                .clip
                .is_some_and(|clip| intersection(clip, bounds).is_some());
            let description = Description {
                parent: self.group_stack.last().copied(),
                order: self.groups.len() + self.descriptions.len(),
                kind: SemanticKind::Text {
                    role: text.role,
                    announce: text.announce,
                },
                key: (text.identity, text.occurrence),
                label: text.value.clone(),
                enabled: true,
                focused: false,
                bounds,
                visible,
                reveal,
            };
            self.queue_reveal(&description);
            self.descriptions.push(description);
            return;
        }
        if let Some(role) = state.downcast_mut::<SemanticRoleControl>() {
            let kind = SemanticKind::Control {
                role: role.role,
                selected: role.selected,
                toggled: role.toggled,
                expanded: role.expanded,
            };
            self.visit_control(id, bounds, &mut role.control, kind);
        } else if let Some(document) = state.downcast_mut::<SemanticDocument>() {
            self.visit_document(id, bounds, document);
        } else if let Some(field) = state.downcast_mut::<SemanticField>() {
            self.visit_field(id, bounds, field);
        } else if let Some(control) = state.downcast_mut::<SemanticControl>() {
            self.visit_control(id, bounds, control, SemanticKind::button());
        }
    }
}

impl Walk {
    fn queue_reveal(&mut self, description: &Description) {
        if let Some(dispatch) = &self.dispatch
            && dispatch.action == Action::ScrollIntoView
            && description == &dispatch.description
            && !description.reveal.is_empty()
        {
            self.reveal = Some((description.reveal.clone(), dispatch.permit.clone()));
        }
    }

    fn groups_valid(&self) -> bool {
        if self.invalid_groups || !self.group_stack.is_empty() {
            return false;
        }
        let mut seen = HashSet::new();
        for group in &self.groups {
            if group.parent.is_some_and(|parent| !seen.contains(&parent))
                || !seen.insert(group.identity)
            {
                return false;
            }
        }
        self.descriptions
            .iter()
            .all(|item| item.parent.is_none_or(|parent| seen.contains(&parent)))
    }

    fn visit_control(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        control: &mut SemanticControl,
        kind: SemanticKind,
    ) {
        if !finite_bounds(bounds) {
            return;
        }
        let reveal = reveal_moves(bounds, &self.scroll_ancestors);
        let bounds = translated(bounds, self.offset);
        let visible = self
            .clip
            .is_some_and(|clip| intersection(clip, bounds).is_some());
        let description = Description {
            parent: self.group_stack.last().copied(),
            order: self.groups.len() + self.descriptions.len(),
            kind,
            key: (control.identity, control.occurrence),
            label: control.label.clone(),
            enabled: control.enabled,
            focused: control.focused,
            bounds,
            visible,
            reveal,
        };
        self.queue_reveal(&description);
        if let Some(dispatch) = &self.dispatch
            && !self.invoked
            && description == dispatch.description
            && description.enabled
        {
            match dispatch.action {
                Action::Click if description.visible => {
                    if let Some(activate) = control.activate.take() {
                        self.invoked = activate(dispatch.permit.clone());
                    }
                }
                Action::Focus => {
                    self.focus = id.cloned().map(|id| (id, dispatch.permit.clone()));
                    self.focus_moves = description.reveal.clone();
                }
                _ => {}
            }
        }
        self.descriptions.push(description);
    }

    fn visit_document(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        document: &mut SemanticDocument,
    ) {
        if !finite_bounds(bounds) || !valid_document(&document.viewport) {
            return;
        }
        let reveal = reveal_moves(bounds, &self.scroll_ancestors);
        let bounds = translated(bounds, self.offset);
        let visible = self
            .clip
            .is_some_and(|clip| intersection(clip, bounds).is_some());
        let description = Description {
            parent: self.group_stack.last().copied(),
            order: self.groups.len() + self.descriptions.len(),
            kind: SemanticKind::Document {
                viewport: document.viewport.clone(),
                announcements: document.announcements,
                has_handler: document.act.is_some(),
            },
            key: (document.identity, document.occurrence),
            label: document.label.clone(),
            enabled: document.enabled,
            focused: document.focused,
            bounds,
            visible,
            reveal,
        };
        self.queue_reveal(&description);
        if let Some(dispatch) = &self.dispatch
            && !self.invoked
            && description == dispatch.description
            && description.enabled
        {
            if dispatch.action == Action::Focus {
                self.focus = id.cloned().map(|id| (id, dispatch.permit.clone()));
                self.focus_moves = description.reveal.clone();
            } else if description.visible
                && let Some(action) = document_action(
                    &document.viewport,
                    &dispatch.document_ids,
                    dispatch.action,
                    dispatch.data.as_ref(),
                )
                && let Some(act) = document.act.take()
            {
                self.invoked = act(action, dispatch.permit.clone());
            }
        }
        self.descriptions.push(description);
    }

    fn visit_field(&mut self, id: Option<&Id>, bounds: Rectangle, field: &mut SemanticField) {
        if !valid_field(&field.value, field.selection) {
            return;
        }
        if !finite_bounds(bounds) {
            return;
        }
        let reveal = reveal_moves(bounds, &self.scroll_ancestors);
        let bounds = translated(bounds, self.offset);
        let visible = self
            .clip
            .is_some_and(|clip| intersection(clip, bounds).is_some());
        let description = Description {
            parent: self.group_stack.last().copied(),
            order: self.groups.len() + self.descriptions.len(),
            kind: SemanticKind::Field {
                value: field.value.clone(),
                selection: field.selection,
                read_only: field.read_only,
                required: field.required,
                invalid: field.invalid,
                has_editor: field.edit.is_some(),
            },
            key: (field.identity, field.occurrence),
            label: field.label.clone(),
            enabled: field.enabled,
            focused: field.focused,
            bounds,
            visible,
            reveal,
        };
        self.queue_reveal(&description);
        if let Some(dispatch) = &self.dispatch
            && !self.invoked
            && description == dispatch.description
            && description.enabled
        {
            if dispatch.action == Action::Focus {
                self.focus = id.cloned().map(|id| (id, dispatch.permit.clone()));
                self.focus_moves = description.reveal.clone();
            } else if description.visible
                && let Some(action) = field_action(
                    &description,
                    dispatch.action,
                    dispatch.data.as_ref(),
                    dispatch.text_node,
                )
                && let Some(edit) = field.edit.take()
            {
                self.invoked = edit(action, dispatch.permit.clone());
            }
        }
        self.descriptions.push(description);
    }
}

fn hierarchy_children(
    descriptions: &[Description],
    groups: &[GroupDescription],
    records: &HashMap<(OpaqueId, OpaqueId), Record>,
    group_ids: &HashMap<OpaqueId, NodeId>,
) -> HashMap<Option<OpaqueId>, Vec<NodeId>> {
    let mut ordered: Vec<_> = descriptions
        .iter()
        .map(|item| (item.order, item.parent, records[&item.key].id))
        .chain(
            groups
                .iter()
                .map(|group| (group.order, group.parent, group_ids[&group.identity])),
        )
        .collect();
    ordered.sort_by_key(|item| item.0);
    let mut children: HashMap<Option<OpaqueId>, Vec<NodeId>> = HashMap::new();
    for (_, parent, id) in ordered {
        children.entry(parent).or_default().push(id);
    }
    children
}

fn reconcile_records(
    records: &mut HashMap<(OpaqueId, OpaqueId), Record>,
    descriptions: &[Description],
) {
    let retained: HashSet<_> = descriptions.iter().map(|item| item.key).collect();
    records.retain(|key, _| retained.contains(key));
    for description in descriptions {
        match records.get_mut(&description.key) {
            Some(record) if record.description == *description => {}
            Some(record) => {
                if matches!(description.kind, SemanticKind::Document { .. })
                    && record.document_ids.is_empty()
                {
                    record.document_ids = (0..MAX_DOCUMENT_ROWS)
                        .map(|_| NodeId(OpaqueId::new().0))
                        .collect();
                }
                record.description = description.clone();
                record.lease = Arc::new(());
            }
            None => {
                let _ = records.insert(
                    description.key,
                    Record {
                        id: NodeId(OpaqueId::new().0),
                        text_id: NodeId(OpaqueId::new().0),
                        document_ids: if matches!(description.kind, SemanticKind::Document { .. }) {
                            (0..MAX_DOCUMENT_ROWS)
                                .map(|_| NodeId(OpaqueId::new().0))
                                .collect()
                        } else {
                            Vec::new()
                        },
                        description: description.clone(),
                        lease: Arc::new(()),
                    },
                );
            }
        }
    }
}

fn active_epoch(shared: &Shared, epoch: u64) -> bool {
    shared.active.load(Ordering::Acquire) && epoch == shared.epoch.load(Ordering::Acquire)
}

fn event_matches_record(event: &BridgeEvent, record: &Record) -> bool {
    event.request.target_node == record.id
        && event
            .node_lease
            .upgrade()
            .is_some_and(|queued| Arc::ptr_eq(&queued, &record.lease))
}

fn apply_current_focus(id: Id, permit: ActionPermit, apply: impl FnOnce(Id)) -> bool {
    // Native deactivation can race the preceding current-tree walk.
    // The final admission point is immediately before the actual operation.
    if !permit.consume() {
        return false;
    }
    apply(id);
    true
}

/// Opaque native accessibility state owned by the corresponding runtime window.
///
/// This type is exposed by feature-enabled window interfaces. The runtime
/// controls its construction and lifecycle; no application closure is retained.
pub struct WindowBridge {
    adapter: Adapter,
    // Drop the adapter before the last native-window owner, including failed setup.
    _window: Arc<winit::window::Window>,
    token: OpaqueId,
    root: NodeId,
    shared: Arc<Shared>,
    records: HashMap<(OpaqueId, OpaqueId), Record>,
    group_ids: HashMap<OpaqueId, NodeId>,
    last: Option<(
        Rectangle,
        f32,
        Vec<Description>,
        &'static str,
        Vec<GroupDescription>,
    )>,
}

impl fmt::Debug for WindowBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WindowBridge(..)")
    }
}

impl WindowBridge {
    pub(crate) fn new(
        event_loop: &winit::event_loop::ActiveEventLoop,
        window: Arc<winit::window::Window>,
        sender: Sender,
    ) -> Self {
        let token = OpaqueId::new();
        let root = NodeId(OpaqueId::new().0);
        // An explicit root marker arrives with the first widget traversal.
        let node = root_node(GENERIC_ROOT_LABEL);
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            active: AtomicBool::new(false),
            epoch: AtomicU64::new(1),
            node_leases: Mutex::new(HashMap::new()),
            needs_update: AtomicBool::new(true),
            snapshot: Mutex::new(TreeUpdate {
                nodes: vec![(root, node)],
                tree: Some(TreeInfo::new(root)),
                tree_id: TreeId::ROOT,
                focus: root,
            }),
        });
        let handler = Handler {
            window: token,
            shared: shared.clone(),
            sender,
        };
        let adapter = Adapter::with_direct_handlers(
            event_loop,
            &window,
            handler.clone(),
            handler.clone(),
            handler,
        );
        Self {
            adapter,
            _window: window,
            token,
            root,
            shared,
            records: HashMap::new(),
            group_ids: HashMap::new(),
            last: None,
        }
    }

    pub(crate) fn process_event(
        &mut self,
        window: &winit::window::Window,
        event: &winit::event::WindowEvent,
    ) {
        self.adapter.process_event(window, event);
    }

    pub(crate) fn owns(&self, event: &BridgeEvent) -> bool {
        self.token == event.window
    }

    pub(crate) fn refresh<Message, Theme, Renderer: crate::core::Renderer>(
        &mut self,
        ui: &mut UserInterface<'_, Message, Theme, Renderer>,
        renderer: &Renderer,
        viewport: Rectangle,
        scale: f32,
    ) {
        let mut walk = Walk::new(viewport);
        ui.operate(renderer, &mut walk);
        if !walk.groups_valid() {
            // A malformed explicit hierarchy never leaves actionable orphan nodes.
            walk.groups.clear();
            walk.descriptions.clear();
        }
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        for item in &walk.descriptions {
            if !seen.insert(item.key) {
                let _ = duplicates.insert(item.key);
            }
        }
        walk.descriptions
            .retain(|item| !duplicates.contains(&item.key));
        let root_label = walk.root_label();
        let snapshot = (viewport, scale, walk.descriptions, root_label, walk.groups);
        let changed = self.last.as_ref() != Some(&snapshot);
        if changed {
            reconcile_records(&mut self.records, &snapshot.2);
            let group_set: HashSet<_> = snapshot.4.iter().map(|group| group.identity).collect();
            self.group_ids
                .retain(|identity, _| group_set.contains(identity));
            for group in &snapshot.4 {
                let _ = self
                    .group_ids
                    .entry(group.identity)
                    .or_insert_with(|| NodeId(OpaqueId::new().0));
            }
            let mut root = root_node(snapshot.3);
            root.set_bounds(Rect::new(
                0.0,
                0.0,
                f64::from(viewport.width),
                f64::from(viewport.height),
            ));
            root.set_transform(Affine::scale(f64::from(scale)));
            let mut nodes = Vec::new();
            let children =
                hierarchy_children(&snapshot.2, &snapshot.4, &self.records, &self.group_ids);
            let mut focus = self.root;
            for description in &snapshot.2 {
                let record = &self.records[&description.key];
                let (mut node, extras) =
                    if matches!(description.kind, SemanticKind::Document { .. }) {
                        document_nodes(description, &record.document_ids)
                    } else {
                        let (node, text) = semantic_nodes(description, record.text_id);
                        (
                            node,
                            text.into_iter()
                                .map(|text| (record.text_id, text))
                                .collect(),
                        )
                    };
                if !matches!(
                    description.kind,
                    SemanticKind::Text { .. } | SemanticKind::Document { .. }
                ) {
                    node.set_label(description.label.clone());
                }
                let bounds = description.bounds;
                node.set_bounds(Rect::new(
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    f64::from(bounds.x + bounds.width),
                    f64::from(bounds.y + bounds.height),
                ));
                add_reveal_action(&mut node, description);
                if !description.enabled {
                    node.set_disabled();
                }
                if description.focused {
                    focus = record.id;
                }

                nodes.push((record.id, node));
                nodes.extend(extras);
            }
            for group in &snapshot.4 {
                let id = self.group_ids[&group.identity];
                let mut node = Node::new(group_role(group.role));
                node.set_label(group.label.clone());
                let bounds = group.bounds;
                node.set_bounds(Rect::new(
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    f64::from(bounds.x + bounds.width),
                    f64::from(bounds.y + bounds.height),
                ));
                node.set_children(
                    children
                        .get(&Some(group.identity))
                        .cloned()
                        .unwrap_or_default(),
                );
                nodes.push((id, node));
            }
            root.set_children(children.get(&None).cloned().unwrap_or_default());
            nodes.insert(0, (self.root, root));
            *self
                .shared
                .node_leases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = self
                .records
                .values()
                .map(|record| (record.id, Arc::downgrade(&record.lease)))
                .collect();
            *self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = TreeUpdate {
                nodes,
                tree: Some(TreeInfo::new(self.root)),
                tree_id: TreeId::ROOT,
                focus,
            };
            self.last = Some(snapshot);
        }
        let initial = self.shared.needs_update.swap(false, Ordering::AcqRel);
        if changed || initial {
            let update = self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.adapter.update_if_active(|| update);
        }
    }

    pub(crate) fn dispatch<Message, Theme, Renderer: crate::core::Renderer>(
        &mut self,
        event: BridgeEvent,
        ui: &mut UserInterface<'_, Message, Theme, Renderer>,
        renderer: &Renderer,
        viewport: Rectangle,
        scale: f32,
    ) -> bool {
        self.refresh(ui, renderer, viewport, scale);
        if !self.owns(&event)
            || !active_epoch(&self.shared, event.epoch)
            || event.request.target_tree != TreeId::ROOT
        {
            return false;
        }
        let Some(record) = self
            .records
            .values()
            .find(|record| record.id == event.request.target_node)
        else {
            return false;
        };
        if !event_matches_record(&event, record)
            || (!record.description.enabled && event.request.action != Action::ScrollIntoView)
        {
            return false;
        }
        let mut walk = Walk::new(viewport);
        walk.dispatch = Some(Dispatch {
            description: record.description.clone(),
            action: event.request.action,
            data: event.request.data,
            text_node: record.text_id,
            document_ids: record.document_ids.clone(),
            permit: ActionPermit {
                window: Arc::downgrade(&self.shared),
                epoch: event.epoch,
                node: Arc::downgrade(&record.lease),
                consumed: Arc::new(AtomicBool::new(false)),
            },
        });
        ui.operate(renderer, &mut walk);
        if let Some((id, permit)) = walk.focus {
            return apply_current_focus(id, permit, |id| {
                ui.operate(
                    renderer,
                    &mut RevealScroll {
                        moves: walk.focus_moves,
                        index: 0,
                    },
                );
                ui.operate(renderer, &mut operation::focusable::focus::<()>(id));
            });
        }
        if let Some((moves, permit)) = walk.reveal {
            if !permit.consume() {
                return false;
            }
            ui.operate(renderer, &mut RevealScroll { moves, index: 0 });
            return true;
        }
        walk.invoked
    }
}

impl Drop for WindowBridge {
    fn drop(&mut self) {
        self.shared.alive.store(false, Ordering::Release);
        self.shared.active.store(false, Ordering::Release);
        let _ = self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        self.records.clear();
        self.shared
            .node_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.group_ids.clear();
        // Adapter::drop removes this window. The vendor Unix worker is a
        // process-lifetime singleton, not an owned/joined per-window worker.
    }
}

#[cfg(test)]
#[path = "accessibility/delivery_tests.rs"]
mod delivery_tests;

#[cfg(test)]
#[path = "accessibility/action_tests.rs"]
mod action_tests;
