//! Explicit main-app common controls; no automatic text/value harvesting.
//! Private draft: fields, modal hierarchy and custom surfaces remain in progress.
#![forbid(unsafe_code)]

use iced::advanced::widget::operation::{Focusable, Operation};
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Subscription, Theme, Vector};
use iced_winit::accessibility::{
    ActionPermit, ControlRole, OpaqueId, SemanticControl, SemanticRoleControl, SemanticRoot,
};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Poll};
use tokio::sync::mpsc;

/// The only value queued by a native activation. It contains no app message,
/// generic app message, form text, credential or private account snapshot.
/// Only explicit public routing targets are retained until ordinary dispatch.
#[derive(Clone)]
pub struct Request {
    permit: ActionPermit,
    epoch: OpaqueId,
    target: Target,
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Request(..)")
    }
}

struct Registration {
    identity: OpaqueId,
    sender: mpsc::Sender<Request>,
}

struct Broker {
    current_epoch: Mutex<OpaqueId>,
    alive: AtomicBool,
    current: Mutex<Option<Registration>>,
}

/// Sole app-state owner. The subscription and temporary widget callbacks keep
/// weak references, so neither can extend this owner's lifetime.
pub(super) struct Accessibility {
    identity: OpaqueId,
    epoch: OpaqueId,
    broker: Arc<Broker>,
}

impl Accessibility {
    pub(super) fn new() -> Self {
        let epoch = OpaqueId::new();
        Self {
            identity: OpaqueId::new(),
            epoch,
            broker: Arc::new(Broker {
                current_epoch: Mutex::new(epoch),
                alive: AtomicBool::new(true),
                current: Mutex::new(None),
            }),
        }
    }

    /// Called after a reducer changes control scope, enablement, shutdown
    /// state, or account ownership. A new opaque token rejects disable/re-enable
    /// ABA even when multiple messages precede the next rendered frame.
    pub(super) fn invalidate(&mut self) {
        self.epoch = OpaqueId::new();
        if let Ok(mut current) = self.broker.current_epoch.lock() {
            *current = self.epoch;
        }
    }

    pub(super) fn accept(&self, request: Request, state: &super::State) -> Option<super::Message> {
        let Request {
            permit,
            epoch,
            target,
        } = request;
        let message = target.resolve(state)?;
        self.admit(epoch, || permit.consume()).then_some(message)
    }

    // Keep the actual app gate directly testable without manufacturing a native
    // permit. The real accept path above always supplies ActionPermit::consume.
    fn admit(&self, epoch: OpaqueId, consume: impl FnOnce() -> bool) -> bool {
        self.epoch == epoch && self.broker.alive.load(Ordering::Acquire) && consume()
    }

    pub(super) fn subscription(&self) -> Subscription<Request> {
        Subscription::run_with(
            StreamIdentity {
                identity: self.identity,
                broker: Arc::downgrade(&self.broker),
            },
            request_stream,
        )
    }
}

impl Drop for Accessibility {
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
    fn publish(self, permit: ActionPermit, target: Target) -> bool {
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
                .try_send(Request {
                    permit,
                    epoch: self.epoch,
                    target,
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
    receiver: mpsc::Receiver<Request>,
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
    type Item = Request;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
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

pub(super) fn control<'a, Message: 'a>(
    owner: &Accessibility,
    keyboard_id: Id,
    label: String,
    metadata: Metadata,
    target: Option<Target>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Control {
        epoch: owner.epoch,
        keyboard_id,
        label,
        metadata,
        enabled: target.is_some(),
        target,
        publisher: Publisher {
            broker: Arc::downgrade(&owner.broker),
            epoch: owner.epoch,
        },
        content: content.into(),
    })
}

struct Control<'a, Message, R = Renderer> {
    epoch: OpaqueId,
    keyboard_id: Id,
    label: String,
    metadata: Metadata,
    enabled: bool,
    target: Option<Target>,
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

impl<Message, R: renderer::Renderer> Control<'_, Message, R> {
    fn initial_state(&self) -> SemanticState {
        SemanticState {
            identity: OpaqueId::new(),
            epoch: self.epoch,
            keyboard_id: self.keyboard_id.clone(),
            enabled: self.enabled,
            occurrence: OpaqueId::new(),
        }
    }

    fn reconcile(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<SemanticState>();
        if state.keyboard_id != self.keyboard_id {
            *state = self.initial_state();
        } else if state.epoch != self.epoch || state.enabled != self.enabled {
            state.epoch = self.epoch;
            state.enabled = self.enabled;
            state.occurrence = OpaqueId::new();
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

impl<Message, R: renderer::Renderer> Widget<Message, Theme, R> for Control<'_, Message, R> {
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
        let current = tree.state.downcast_ref::<SemanticState>();
        let occurrence = current.occurrence;
        let identity = current.identity;
        let publisher = self.publisher.clone();
        let control = SemanticControl {
            identity,
            occurrence,
            label: self.label.clone(),
            enabled: self.enabled,
            focused: focus.focused,
            activate: self.target.clone().map(|target| {
                Box::new(move |permit| publisher.publish(permit, target))
                    as Box<dyn FnOnce(ActionPermit) -> bool + Send>
            }),
        };
        let mut described = SemanticRoleControl {
            control,
            role: self.metadata.role,
            selected: self.metadata.selected,
            toggled: self.metadata.toggled,
            expanded: self.metadata.expanded,
        };
        operation.custom(Some(&self.keyboard_id), layout.bounds(), &mut described);
        // Tests may observe the target actually rendered by this control. This
        // clone grants no native ActionPermit and cannot change the live target.
        #[cfg(test)]
        if let Some(mut target) = self.target.clone() {
            operation.custom(Some(&self.keyboard_id), layout.bounds(), &mut target);
        }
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

pub(crate) fn root<'a, Message: 'a, F: Fn(&iced::window::Event) -> Option<Message> + 'a>(
    content: impl Into<Element<'a, Message>>,
    window_event: F,
) -> Element<'a, Message> {
    Element::new(SemanticRootWidget {
        content: content.into(),
        window_event,
    })
}

struct SemanticRootWidget<'a, Message, F> {
    content: Element<'a, Message>,
    window_event: F,
}

impl<Message, F: Fn(&iced::window::Event) -> Option<Message>> Widget<Message, Theme, Renderer>
    for SemanticRootWidget<'_, Message, F>
{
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
        let mut root = SemanticRoot { label: "Centeral" };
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
        if let Event::Window(event) = event
            && let Some(message) = (self.window_event)(event)
        {
            shell.publish(message);
        }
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

/// Explicit typed targets; field edits may transiently carry bounded protected text.
/// Request Debug is redacted; field text is never a label or persistent semantic context.
#[derive(Clone)]
pub(super) enum Target {
    SetFieldValue(fields::FieldId, String),
    SelectField(fields::SelectionTarget),
    #[cfg(feature = "legacy-client-regressions")]
    Ssh(super::features::ssh::ssh_access::Request),
    #[cfg(feature = "legacy-client-regressions")]
    SshControls(super::features::ssh::SemanticTarget),
    #[cfg(feature = "legacy-client-regressions")]
    SshHosting(super::features::ssh::HostingSemanticTarget),
    Files(super::features::files::SemanticTarget),
    #[cfg(all(test, target_os = "linux"))]
    SharedFoldersFixture(super::features::shared_folders::SemanticTarget),
    #[cfg(target_os = "linux")]
    SharedFolders(super::features::shared_folders::SemanticTarget),
    ManagedFolders(super::features::managed_files_view::SemanticTarget),
    OpenAppFolders(String),
    CancelAppRemovalReview(u64),
    Transfers(super::features::transfers::SemanticTarget),
    NetworkVpn(super::features::network_vpn::SemanticTarget),
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    DeviceMesh(super::device_mesh_app::SemanticTarget),
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    Subnets(super::subnet_app::SemanticTarget),
    NetworkPane(super::NetworkPane),
    FilesPane(super::FilesPane),
    #[cfg(feature = "legacy-client-regressions")]
    Desktops(super::features::desktops::accessibility::Request),
    Tunnels(super::features::tunnels::SemanticTarget),
    Dialog(DialogAction),
    Management(super::management::Target),
    Navigate(super::Tab),
    ReviewRequests,
    ToggleNavigation,
    Theme(super::ThemeMode),
    Policy(super::ConnectionPolicy),
    SelectApp(String),
    AppDetails(String, bool),
    AppResourceIdentity(super::AppResourceIdentity, bool),
    SelectSocial(super::SocialSelection),
    BackToSocialList(super::SocialNavigation),
    ToggleGroupResources(super::SocialNavigation, bool),
    SelectTunnel(String, String),
}

impl Target {
    pub(super) fn from_message(message: &super::Message) -> Option<Self> {
        use super::Message;
        Some(match message {
            #[cfg(all(test, target_os = "linux"))]
            Message::SharedFoldersFixture(super::features::shared_folders::Message::Activate(
                target,
            )) => Self::SharedFoldersFixture(target.clone()),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Message::DeviceMesh(message) => {
                Self::DeviceMesh(super::device_mesh_app::semantic_target(message)?)
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Message::Subnets(message) => {
                Self::Subnets(super::subnet_app::semantic_target(message)?)
            }
            Message::OpenModal(modal) => Self::Dialog(DialogAction::Open(modal.clone())),
            Message::CloseModal => Self::Dialog(DialogAction::Close),
            Message::SwitchDeviceDetails { from, to } => {
                Self::Dialog(DialogAction::SwitchDevice(from.clone(), to.clone()))
            }
            Message::PrimaryAction => Self::Dialog(DialogAction::Primary),
            Message::CreateAccount => Self::Dialog(DialogAction::CreateAccount),
            Message::RetryOpenAccount => Self::Dialog(DialogAction::RetryOpenAccount),
            Message::ConnectAccount => Self::Dialog(DialogAction::Connect),
            Message::CreateGroup => Self::Dialog(DialogAction::CreateGroup),
            Message::ExposeTunnel => Self::Dialog(DialogAction::ExposeTunnel),
            Message::CycleTunnelTransport => Self::Dialog(DialogAction::CycleTransport),
            Message::CreateDeviceInvite => Self::Dialog(DialogAction::CreateInvite),
            Message::JoinDevice => Self::Dialog(DialogAction::Join),
            Message::RestoreAccount => Self::Dialog(DialogAction::Restore),
            Message::RevealSecret => Self::Dialog(DialogAction::Reveal),
            Message::CopySecret => Self::Dialog(DialogAction::CopySecret),
            Message::CopyDeviceIdentity(binding) => {
                Self::Dialog(DialogAction::CopyDeviceIdentity(binding.clone()))
            }
            Message::ToggleDeviceIdentity { binding, expanded } => {
                Self::Dialog(DialogAction::DeviceIdentity(binding.clone(), *expanded))
            }
            Message::DeviceNameAction(binding, action) => {
                Self::Dialog(DialogAction::DeviceName(binding.clone(), *action))
            }
            Message::RequestDeviceRemoval(binding) => {
                Self::Dialog(DialogAction::RequestDeviceRemoval(binding.clone()))
            }
            Message::OpenDeviceSendStatus(binding) => {
                Self::Dialog(DialogAction::OpenDeviceSendStatus(binding.clone()))
            }
            Message::SendFilesToDevice { device, selection } => Self::Dialog(
                DialogAction::SendFilesToDevice(device.clone(), selection.clone()),
            ),
            Message::ConfirmDestructive => Self::Dialog(DialogAction::Confirm),
            Message::ConfirmPermission(id) => Self::Dialog(DialogAction::ConfirmPermission(*id)),
            Message::TogglePermissionDetails { id, expanded } => {
                Self::Dialog(DialogAction::PermissionDetails(*id, *expanded))
            }
            Message::Logout => Self::Dialog(DialogAction::Logout),
            Message::TabChanged(value) => Self::Navigate(*value),
            Message::FilesPaneChanged(value) => Self::FilesPane(*value),
            Message::OpenAppFolders(app) => Self::OpenAppFolders(app.clone()),
            Message::CancelAppRemovalReview(sequence) => Self::CancelAppRemovalReview(*sequence),
            Message::NetworkPaneChanged(value) => Self::NetworkPane(*value),
            Message::ReviewRequests => Self::ReviewRequests,
            Message::ToggleNavigation => Self::ToggleNavigation,
            Message::ThemeChanged(value) => Self::Theme(*value),
            Message::SetConnectionPolicy(value) => Self::Policy(*value),
            Message::SelectApp(value) => Self::SelectApp(value.clone()),
            Message::ViewAppDetails(value) => Self::AppDetails(value.clone(), true),
            Message::BackToAppList(value) => Self::AppDetails(value.clone(), false),
            Message::ToggleAppResourceIdentity { binding, expanded } => {
                Self::AppResourceIdentity(binding.clone(), *expanded)
            }
            Message::SelectSocial(value) => Self::SelectSocial(value.clone()),
            Message::BackToSocialList(binding) => Self::BackToSocialList(binding.clone()),
            Message::ToggleGroupResources { binding, expanded } => {
                Self::ToggleGroupResources(binding.clone(), *expanded)
            }
            Message::SelectTunnel(app, id) => Self::SelectTunnel(app.clone(), id.clone()),
            _ => return None,
        })
    }

    /// Re-resolve only ordinary messages against the current live app state.
    /// The current-tree permit and context epoch already bind visible placement.
    pub(super) fn resolve(self, state: &super::State) -> Option<super::Message> {
        use super::{Message, Screen, SocialSelection, Tab};
        let target = match self {
            #[cfg(all(test, target_os = "linux"))]
            Self::SharedFoldersFixture(target) => {
                return state
                    .shared_folders_fixture
                    .as_ref()?
                    .resolve(target)
                    .map(Message::SharedFoldersFixture);
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::DeviceMesh(target) => {
                return super::device_mesh_app::resolve_semantic(state, target)
                    .map(Message::DeviceMesh);
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            Self::Subnets(target) => {
                return super::subnet_app::resolve_semantic(state, target).map(Message::Subnets);
            }
            Self::Dialog(action) => return action.resolve(state),
            Self::Management(target) => return target.resolve(state),
            Self::SetFieldValue(id, value) => return id.resolve(state, value),
            Self::SelectField(_) => return None,
            #[cfg(feature = "legacy-client-regressions")]
            Self::Ssh(_) => return None,
            other => other,
        };
        if !matches!(state.screen, Screen::Dashboard)
            || state.closing_window.is_some()
            || state.logging_out
            || super::device_inspection::blocks_background(state)
            || super::feature_cleanup_pending(state)
            || super::exit_release_pending(state)
        {
            return None;
        }
        let body = !state.navigation_open;
        Some(match target {
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshControls(target) if body && state.tab == Tab::Ssh && ssh_live(state) => {
                return target.resolve(&state.ssh).map(Message::Ssh);
            }
            #[cfg(feature = "legacy-client-regressions")]
            Self::SshHosting(target) if body && state.tab == Tab::Ssh && ssh_live(state) => {
                return super::features::ssh::resolve_hosting_semantic(&state.ssh, target)
                    .map(Message::Ssh);
            }
            #[cfg(feature = "legacy-client-regressions")]
            Self::Desktops(request) if body && state.tab == Tab::Desktops => {
                return super::features::desktops::accessibility::resolve(&state.desktops, request)
                    .map(Message::Desktops);
            }
            Self::ManagedFolders(target) if super::managed_app::controls_current(state) => {
                return super::features::managed_files_view::resolve_semantic(
                    &state.managed_folders.ui,
                    super::features::managed::state(&state.managed_folders.runtime),
                    target,
                )
                .map(Message::ManagedUi);
            }
            Self::CancelAppRemovalReview(sequence)
                if body
                    && state.tab == Tab::Apps
                    && state
                        .selected_app
                        .as_deref()
                        .and_then(|app| super::managed_app::preparation_view(state, app))
                        == Some((sequence, false)) =>
            {
                Message::CancelAppRemovalReview(sequence)
            }
            Self::OpenAppFolders(app) if super::managed_app::can_open_application(state, &app) => {
                Message::OpenAppFolders(app)
            }
            #[cfg(target_os = "linux")]
            Self::SharedFolders(target)
                if body
                    && state.tab == Tab::Files
                    && state.files_pane == super::FilesPane::SharedFolders
                    && super::shared_folders_app::available(state)
                    && super::shared_folders_app::controls_current(state) =>
            {
                return super::shared_folders_app::resolve_semantic(state, target)
                    .map(Message::SharedFolders);
            }
            Self::Files(target)
                if body
                    && state.tab == Tab::Files
                    && state.files_pane == super::FilesPane::FolderSync =>
            {
                return target.resolve(&state.files).map(Message::Files);
            }
            Self::Transfers(target)
                if body
                    && state.tab == Tab::Files
                    && state.files_pane == super::FilesPane::Send =>
            {
                return super::features::transfers::resolve_semantic(&state.transfers, target)
                    .map(Message::Transfers);
            }
            Self::FilesPane(pane)
                if body
                    && state.tab == Tab::Files
                    && !super::features::transfers::recipient_menu_open(&state.transfers) =>
            {
                #[cfg(target_os = "linux")]
                if pane == super::FilesPane::SharedFolders
                    && !super::shared_folders_app::available(state)
                {
                    return None;
                }
                Message::FilesPaneChanged(pane)
            }
            Self::NetworkPane(pane)
                if body
                    && state.tab == Tab::Tunnels
                    && !super::features::network_vpn::review_open(&state.network_vpn) =>
            {
                Message::NetworkPaneChanged(pane)
            }
            Self::NetworkVpn(target)
                if body
                    && state.tab == Tab::Tunnels
                    && state.network_pane == super::NetworkPane::Internet =>
            {
                return super::features::network_vpn::resolve_semantic(&state.network_vpn, target)
                    .map(Message::NetworkVpn);
            }
            Self::Tunnels(target)
                if body
                    && state.tab == Tab::Tunnels
                    && state.network_pane == super::NetworkPane::Tunnels =>
            {
                return super::features::tunnels::resolve_semantic(&state.tunnels, target)
                    .map(Message::Tunnels);
            }
            Self::Navigate(tab) => Message::TabChanged(tab),
            Self::ReviewRequests => Message::ReviewRequests,
            Self::ToggleNavigation => Message::ToggleNavigation,
            Self::Theme(mode) if body && state.tab == Tab::Account => Message::ThemeChanged(mode),
            Self::Policy(policy)
                if body
                    && state.tab == Tab::Account
                    && super::snapshot_contents_available(state)
                    && state.pending_operation.is_none() =>
            {
                Message::SetConnectionPolicy(policy)
            }
            Self::SelectApp(id)
                if body
                    && state.tab == Tab::Apps
                    && state.snapshot.apps.iter().any(|item| {
                        item.id == id
                            && super::app_matches_query(
                                &item.id,
                                &item.display_name,
                                &state.app_search.to_lowercase(),
                            )
                    }) =>
            {
                Message::SelectApp(id)
            }
            Self::AppDetails(id, show)
                if body
                    && state.tab == Tab::Apps
                    && state.selected_app.as_ref() == Some(&id)
                    && state.snapshot.apps.iter().any(|app| app.id == id)
                    && (!show
                        || state.snapshot.apps.iter().any(|app| {
                            app.id == id
                                && super::app_matches_query(
                                    &app.id,
                                    &app.display_name,
                                    &state.app_search.to_lowercase(),
                                )
                        })) =>
            {
                if show {
                    Message::ViewAppDetails(id)
                } else {
                    Message::BackToAppList(id)
                }
            }
            Self::AppResourceIdentity(binding, expanded)
                if body && super::app_resource_identity_current(state, &binding, expanded) =>
            {
                Message::ToggleAppResourceIdentity { binding, expanded }
            }
            Self::ToggleGroupResources(binding, expanded)
                if body && super::group_resources_current(state, &binding, expanded) =>
            {
                Message::ToggleGroupResources { binding, expanded }
            }
            Self::BackToSocialList(binding)
                if body && super::social_navigation_current(state, &binding) =>
            {
                Message::BackToSocialList(binding)
            }
            Self::SelectSocial(SocialSelection::Group(id))
                if body
                    && state.tab == Tab::People
                    && state.snapshot.groups.iter().any(|item| item.id == id) =>
            {
                Message::SelectSocial(SocialSelection::Group(id))
            }
            Self::SelectSocial(SocialSelection::Person(key))
                if body
                    && state.tab == Tab::People
                    && state.snapshot.people.iter().any(|item| {
                        item.public_key == key
                            && !super::person_has_outgoing_card(&state.snapshot, item)
                    }) =>
            {
                Message::SelectSocial(SocialSelection::Person(key))
            }
            Self::SelectTunnel(app, id)
                if body
                    && state.tab == Tab::AppTunnels
                    && state
                        .snapshot
                        .tunnels
                        .iter()
                        .any(|item| item.owner_app == app && item.id == id) =>
            {
                Message::SelectTunnel(app, id)
            }
            _ => return None,
        })
    }
}

/// Ordinary animation/hover ticks do not revoke requests. Changes to interaction
/// ownership, scope, data or visible filtering do, including ABA before a frame.
#[derive(PartialEq, Eq)]
pub(super) struct Context {
    dashboard: bool,
    account: String,
    provider: Option<super::FeatureBinding>,
    feature_generation: u64,
    startup_sequence: u64,
    files_revision: Option<OpaqueId>,
    transfers_revision: u64,
    managed_folders_revision: u64,
    #[cfg(target_os = "linux")]
    shared_folders_revision: Option<OpaqueId>,
    files_pane: super::FilesPane,
    network_pane: super::NetworkPane,
    vpn_revision: u64,
    #[cfg(feature = "legacy-client-regressions")]
    desktops_scope: super::features::desktops::accessibility::Scope,
    management_scope: super::management::Context,
    tunnels_revision: u64,
    #[cfg(feature = "legacy-client-regressions")]
    ssh_scope: super::features::ssh::ssh_access::Scope,
    #[cfg(feature = "legacy-client-regressions")]
    ssh_controls_revision: Option<OpaqueId>,
    #[cfg(feature = "legacy-client-regressions")]
    ssh_hosting_revision: u64,
    snapshot: (u64, bool),
    incoming_requests: usize,
    tab: super::Tab,
    modal: Option<super::Modal>,
    inspection: Option<super::DeviceDetailsBinding>,
    device_identity_expanded: Option<super::DeviceDetailsBinding>,
    device_presentation: super::device_inspection::Presentation,
    navigation_open: bool,
    closing: Option<iced::window::Id>,
    logging_out: bool,
    pending: Option<&'static str>,
    confirmation: Option<super::DestructiveAction>,
    device_removal_review: Option<super::DeviceDetailsBinding>,
    permission_review: Option<u64>,
    account_action: (bool, bool),
    network_ready: bool,
    secret_visible: bool,
    cleanup: bool,
    release: bool,
    selected_app: Option<String>,
    app_resource_identity: Option<super::AppResourceIdentity>,
    selected_social: Option<super::SocialSelection>,
    group_resources_expanded: Option<super::SocialNavigation>,
    selected_tunnel: Option<(String, String)>,
    searches: (String, String),
    theme: super::ThemeMode,
    policy: super::ConnectionPolicy,
}

pub(super) fn context(state: &super::State) -> Context {
    Context {
        dashboard: matches!(state.screen, super::Screen::Dashboard),
        account: state.public_key.clone(),
        provider: state.feature_binding.clone(),
        feature_generation: state.feature_generation,
        startup_sequence: state.startup_sequence,
        files_revision: super::features::files::semantic_revision(&state.files),
        transfers_revision: super::features::transfers::semantic_revision(&state.transfers),
        managed_folders_revision: super::features::managed_files_view::semantic_revision(
            &state.managed_folders.ui,
        ),
        #[cfg(target_os = "linux")]
        shared_folders_revision: super::shared_folders_app::semantic_revision(state),
        files_pane: state.files_pane,
        network_pane: state.network_pane,
        vpn_revision: super::features::network_vpn::semantic_revision(&state.network_vpn),
        #[cfg(feature = "legacy-client-regressions")]
        desktops_scope: super::features::desktops::accessibility::context(&state.desktops),
        management_scope: super::management::context(state),
        tunnels_revision: super::features::tunnels::semantic_revision(&state.tunnels),
        #[cfg(feature = "legacy-client-regressions")]
        ssh_scope: super::features::ssh::ssh_access::scope(&state.ssh),
        #[cfg(feature = "legacy-client-regressions")]
        ssh_controls_revision: super::features::ssh::semantic_revision(&state.ssh),
        #[cfg(feature = "legacy-client-regressions")]
        ssh_hosting_revision: super::features::ssh::hosting_semantic_revision(&state.ssh),
        snapshot: (
            state.snapshot_generation,
            super::snapshot_contents_available(state),
        ),
        incoming_requests: super::incoming_request_count(state),
        tab: state.tab,
        modal: state.modal.clone(),
        inspection: state.device_inspection.clone(),
        device_identity_expanded: state.device_identity_expanded.clone(),
        device_presentation: state.device_presentation,
        navigation_open: state.navigation_open,
        closing: state.closing_window,
        logging_out: state.logging_out,
        pending: state.pending_operation,
        confirmation: state.pending_destructive.clone(),
        device_removal_review: state.device_removal_review.clone(),
        permission_review: state.pending_permission.as_ref().map(|review| review.id),
        account_action: (
            state.account_open_retry_available,
            state.account_open_request.is_some(),
        ),
        network_ready: super::peer_network_ready(state),
        secret_visible: state.exported_secret.is_some(),
        cleanup: super::feature_cleanup_pending(state),
        release: super::exit_release_pending(state),
        selected_app: state.selected_app.clone(),
        app_resource_identity: state.app_resource_identity.clone(),
        selected_social: state.selected_social.clone(),
        group_resources_expanded: state.group_resources_expanded.clone(),
        selected_tunnel: state.selected_tunnel.clone(),
        searches: (state.app_search.clone(), state.account_search.clone()),
        theme: state.theme_mode,
        policy: state.snapshot.connection_policy,
    }
}

#[cfg(test)]
#[path = "semantics_tests.rs"]
mod tests;

/// Explicit control state, never inferred from presentation or text.
#[derive(Clone, Copy)]
pub(super) struct Metadata {
    pub role: ControlRole,
    pub selected: Option<bool>,
    pub toggled: Option<bool>,
    pub expanded: Option<bool>,
}
impl Metadata {
    pub(super) fn button() -> Self {
        Self {
            role: ControlRole::Button,
            selected: None,
            toggled: None,
            expanded: None,
        }
    }
    pub(super) fn tab(selected: bool) -> Self {
        Self {
            role: ControlRole::Tab,
            selected: Some(selected),
            toggled: None,
            expanded: None,
        }
    }
    pub(super) fn item(selected: bool) -> Self {
        Self {
            role: ControlRole::ListItem,
            selected: Some(selected),
            toggled: None,
            expanded: None,
        }
    }
    pub(super) fn radio(selected: bool) -> Self {
        Self {
            role: ControlRole::RadioButton,
            selected: None,
            toggled: Some(selected),
            expanded: None,
        }
    }
    pub(super) fn menu(expanded: bool) -> Self {
        Self {
            role: ControlRole::Button,
            selected: None,
            toggled: None,
            expanded: Some(expanded),
        }
    }
}

/// Actual target membership AND visible logical row occurrences revoke queued
/// actions before a new widget frame. Read request IDs/last-seen timestamps do
/// not. Labels/bounds are separately tracked by the bridge; a rename matters
/// here only when it changes an actual search-filtered row's visibility.
#[derive(PartialEq, Eq)]
pub(super) struct TargetInventory {
    apps: std::collections::BTreeSet<String>,
    groups: std::collections::BTreeSet<String>,
    people: std::collections::BTreeSet<String>,
    tunnels: std::collections::BTreeSet<(String, String)>,
    visible_app_rows: std::collections::BTreeSet<String>,
    visible_person_rows: std::collections::BTreeSet<String>,
    shared_group_rows: std::collections::BTreeSet<(String, String)>,
}
pub(super) fn target_inventory(state: &super::State) -> TargetInventory {
    let query = state.app_search.to_lowercase();
    let people_page = state.tab == super::Tab::People;
    let selected_person = people_page
        .then_some(state.selected_social.as_ref())
        .flatten()
        .and_then(|selection| match selection {
            super::SocialSelection::Person(key) => state.snapshot.people.iter().find(|person| {
                person.public_key == *key
                    && !super::person_has_outgoing_card(&state.snapshot, person)
            }),
            _ => None,
        });
    TargetInventory {
        apps: state
            .snapshot
            .apps
            .iter()
            .map(|row| row.id.clone())
            .collect(),
        groups: state
            .snapshot
            .groups
            .iter()
            .map(|row| row.id.clone())
            .collect(),
        people: state
            .snapshot
            .people
            .iter()
            .map(|row| row.public_key.clone())
            .collect(),
        tunnels: state
            .snapshot
            .tunnels
            .iter()
            .map(|row| (row.owner_app.clone(), row.id.clone()))
            .collect(),
        visible_app_rows: state
            .snapshot
            .apps
            .iter()
            .filter(|row| {
                state.tab == super::Tab::Apps
                    && super::app_matches_query(&row.id, &row.display_name, &query)
            })
            .map(|row| row.id.clone())
            .collect(),
        visible_person_rows: state
            .snapshot
            .people
            .iter()
            .filter(|person| {
                people_page && !super::person_has_outgoing_card(&state.snapshot, person)
            })
            .map(|person| person.public_key.clone())
            .collect(),
        shared_group_rows: selected_person
            .into_iter()
            .flat_map(|person| {
                state
                    .snapshot
                    .groups
                    .iter()
                    .filter(move |group| super::group_contains_person(group, &person.public_key))
                    .map(move |group| (person.public_key.clone(), group.id.clone()))
            })
            .collect(),
    }
}
pub(super) fn may_change_targets(message: &super::Message) -> bool {
    // These two high-frequency display-only reducers do not mutate snapshots.
    // Other ordinary messages retain the conservative actual-membership check.
    !matches!(
        message,
        super::Message::AnimationTick | super::Message::NavigationHovered(_)
    )
}

/// Dialog actions contain no draft, capability or credential. They re-enter the
/// same reducer and confirmation flow as the current visible button.
#[derive(Clone)]
pub(super) enum DialogAction {
    Open(super::Modal),
    SwitchDevice(super::DeviceDetailsBinding, super::DeviceDetailsBinding),
    Close,
    Primary,
    CreateAccount,
    RetryOpenAccount,
    Connect,
    CreateGroup,
    ExposeTunnel,
    CycleTransport,
    CreateInvite,
    Join,
    Restore,
    Reveal,
    CopySecret,
    CopyDeviceIdentity(super::DeviceDetailsBinding),
    DeviceIdentity(super::DeviceDetailsBinding, bool),
    DeviceName(super::DeviceDetailsBinding, super::device_rename::Action),
    RequestDeviceRemoval(super::DeviceDetailsBinding),
    OpenDeviceSendStatus(super::DeviceDetailsBinding),
    SendFilesToDevice(
        super::DeviceDetailsBinding,
        super::features::transfers::DeviceRecipientSelection,
    ),
    Confirm,
    ConfirmPermission(u64),
    PermissionDetails(u64, bool),
    Logout,
}
impl DialogAction {
    fn resolve(self, state: &super::State) -> Option<super::Message> {
        use super::{Message, Modal, Screen};
        if state.closing_window.is_some()
            || state.logging_out
            || super::feature_cleanup_pending(state)
            || super::exit_release_pending(state)
        {
            return None;
        }
        let ready = state.pending_operation.is_none();
        let in_modal = |expected| state.modal.as_ref() == Some(&expected);
        Some(match self {
            Self::Open(Modal::DeviceDetails(binding))
                if ready
                    && state.modal.is_none()
                    && state.device_inspection.is_none()
                    && super::device_details_current(state, &binding) =>
            {
                Message::OpenModal(Modal::DeviceDetails(binding))
            }
            Self::Open(Modal::DeviceDetails(_)) => return None,
            Self::SwitchDevice(from, to)
                if super::device_browser_switch_current(state, &from, &to) =>
            {
                Message::SwitchDeviceDetails { from, to }
            }
            Self::SwitchDevice(..) => return None,
            Self::Open(modal) if ready && !super::device_inspection::blocks_background(state) => {
                Message::OpenModal(modal)
            }
            Self::CopyDeviceIdentity(binding)
                if super::device_inspection::active_binding(state) == Some(&binding)
                    && super::device_details_current(state, &binding) =>
            {
                Message::CopyDeviceIdentity(binding)
            }
            Self::DeviceIdentity(binding, expanded)
                if super::device_identity_current(state, &binding, expanded) =>
            {
                Message::ToggleDeviceIdentity { binding, expanded }
            }
            Self::DeviceName(binding, action)
                if super::device_rename::enabled(state, &binding, action) =>
            {
                Message::DeviceNameAction(binding, action)
            }
            Self::RequestDeviceRemoval(binding)
                if super::device_details_remove_current(state, &binding) =>
            {
                Message::RequestDeviceRemoval(binding)
            }
            Self::OpenDeviceSendStatus(binding)
                if super::device_send_status_current(state, &binding) =>
            {
                Message::OpenDeviceSendStatus(binding)
            }
            Self::SendFilesToDevice(device, selection)
                if super::device_send_current(state, &device, &selection) =>
            {
                Message::SendFilesToDevice { device, selection }
            }
            Self::Close if state.modal.is_some() || state.device_inspection.is_some() => {
                Message::CloseModal
            }
            Self::Primary
                if ready
                    && !super::device_inspection::blocks_background(state)
                    && !state.navigation_open
                    && matches!(state.screen, Screen::Dashboard)
                    && super::primary_action_label(state.tab).is_some() =>
            {
                Message::PrimaryAction
            }
            Self::CreateAccount
                if ready
                    && state.modal.is_none()
                    && matches!(state.screen, Screen::Welcome)
                    && state.public_key.is_empty() =>
            {
                Message::CreateAccount
            }
            Self::RetryOpenAccount
                if ready
                    && state.modal.is_none()
                    && matches!(state.screen, Screen::Welcome)
                    && state.public_key.is_empty()
                    && state.account_open_retry_available
                    && state.account_open_request.is_none()
                    && !state.logging_out =>
            {
                Message::RetryOpenAccount
            }
            Self::Connect if ready && in_modal(Modal::Connect) => Message::ConnectAccount,
            Self::CreateGroup if ready && in_modal(Modal::CreateGroup) => Message::CreateGroup,
            Self::ExposeTunnel if ready && in_modal(Modal::ExposeTunnel) => Message::ExposeTunnel,
            Self::CycleTransport if ready && in_modal(Modal::ExposeTunnel) => {
                Message::CycleTunnelTransport
            }
            Self::CreateInvite
                if ready
                    && in_modal(Modal::AddDevice)
                    && super::peer_network_ready(state)
                    && !state
                        .current_invite
                        .as_ref()
                        .is_some_and(|invite| invite.usable(true)) =>
            {
                Message::CreateDeviceInvite
            }
            Self::Join if ready && in_modal(Modal::JoinDevice) => Message::JoinDevice,
            Self::Restore if ready && in_modal(Modal::RestoreAccount) => Message::RestoreAccount,
            Self::Reveal if in_modal(Modal::ExportSecret) && state.exported_secret.is_none() => {
                Message::RevealSecret
            }
            Self::CopySecret
                if in_modal(Modal::ExportSecret) && state.exported_secret.is_some() =>
            {
                Message::CopySecret
            }
            Self::Confirm
                if ready
                    && in_modal(Modal::ConfirmDestructive)
                    && state.pending_destructive.is_some()
                    && super::device_removal_confirmation_current(state)
                    && (!matches!(
                        state.pending_destructive,
                        Some(super::DestructiveAction::DeleteApp(_))
                    ) || super::managed_app::reviewed_registration(state).is_some()) =>
            {
                Message::ConfirmDestructive
            }
            Self::ConfirmPermission(id)
                if ready
                    && in_modal(Modal::ReviewPermission)
                    && super::permissions::can_confirm(state, id) =>
            {
                Message::ConfirmPermission(id)
            }
            Self::PermissionDetails(id, expanded)
                if ready
                    && in_modal(Modal::ReviewPermission)
                    && super::permissions::can_toggle_folder_details(state, id, expanded) =>
            {
                Message::TogglePermissionDetails { id, expanded }
            }
            Self::Logout if ready && in_modal(Modal::ConfirmLogout) => Message::Logout,
            _ => return None,
        })
    }
}

#[path = "fields.rs"]
pub(super) mod fields;
impl Request {
    pub(super) fn is_field_selection(&self) -> bool {
        matches!(&self.target, Target::SelectField(_))
    }
}

#[cfg(test)]
#[path = "management_tests.rs"]
mod management_tests;

/// Same app-owner gates for initial SSH requests and delayed editor selection.
/// Feature dispatch additionally checks its actual context, mode and session revisions.
#[cfg(feature = "legacy-client-regressions")]
pub(super) fn ssh_live(state: &super::State) -> bool {
    matches!(state.screen, super::Screen::Dashboard)
        && state.tab == super::Tab::Ssh
        && !state.public_key.is_empty()
        && state.modal.is_none()
        && !state.navigation_open
        && state.closing_window.is_none()
        && !state.logging_out
        && !super::feature_cleanup_pending(state)
        && !super::exit_release_pending(state)
}

impl Accessibility {
    #[cfg(feature = "legacy-client-regressions")]
    pub(super) fn ssh_access(&self) -> super::features::ssh::ssh_access::Access {
        let epoch = self.epoch;
        let publisher = Publisher {
            broker: Arc::downgrade(&self.broker),
            epoch,
        };
        let weak = Arc::downgrade(&self.broker);
        super::features::ssh::ssh_access::Access {
            epoch,
            publish: Arc::new(move |request, permit| {
                publisher.clone().publish(permit, Target::Ssh(request))
            }),
            live: Arc::new(move |expected| {
                weak.upgrade().is_some_and(|broker| {
                    broker.alive.load(Ordering::Acquire)
                        && broker
                            .current_epoch
                            .lock()
                            .is_ok_and(|current| *current == expected)
                })
            }),
        }
    }
}
impl Request {
    #[cfg(feature = "legacy-client-regressions")]
    pub(super) fn is_ssh(&self) -> bool {
        matches!(&self.target, Target::Ssh(_))
    }
}
#[cfg(feature = "legacy-client-regressions")]
pub(super) fn dispatch_ssh(
    state: &mut super::State,
    request: Request,
) -> iced::Task<super::Message> {
    let Request {
        permit,
        epoch,
        target,
    } = request;
    if !ssh_live(state) || !state.accessibility.admit(epoch, || true) {
        return iced::Task::none();
    }
    let Target::Ssh(request) = target else {
        return iced::Task::none();
    };
    let access = state.accessibility.ssh_access();
    // No generic accept/consume here: the exact feature operation owns final admission.
    super::features::ssh::ssh_access::dispatch(&mut state.ssh, request, permit, &access)
        .map(super::Message::Ssh)
}

#[cfg(test)]
mod files_pane_admission_tests {
    use super::*;
    use crate::app::{self, FilesPane, Message, Screen, Tab, features::files};

    fn dashboard() -> app::State {
        let mut state = app::empty_fixture_state::empty_state();
        state.screen = Screen::Dashboard;
        state.tab = Tab::Files;
        state.public_key = "owned-fixture".into();
        state.snapshot.local_public_key = state.public_key.clone();
        state.snapshot_loaded = true;
        state
    }

    #[test]
    fn hidden_folder_sync_field_rejects_edit_without_losing_its_draft() {
        let mut state = dashboard();
        state.files = files::render_fixture(files::RenderFixture::Draft);
        let target = files::name_field_fixture_target(&state.files).unwrap();
        let field = fields::FieldId::Files(target.clone());
        assert!(field.enabled(&state));
        assert!(matches!(
            field.clone().resolve(&state, "Updated name".into()),
            Some(Message::Files(_))
        ));
        let original = files::semantic_field_value(&state.files, &target)
            .unwrap()
            .to_owned();
        let sync_context = context(&state);
        state.files_pane = FilesPane::Send;
        assert!(sync_context != context(&state));
        assert!(!field.enabled(&state));
        assert!(
            field
                .clone()
                .resolve(&state, "Hidden edit".into())
                .is_none()
        );
        state.files_pane = FilesPane::FolderSync;
        assert_eq!(
            files::semantic_field_value(&state.files, &target),
            Some(original.as_str())
        );
        assert!(field.enabled(&state));
    }

    #[test]
    fn pane_switch_aba_revokes_old_tree_and_hidden_pane_targets() {
        let mut state = dashboard();
        let queued = state.accessibility.epoch;
        for pane in [FilesPane::Send, FilesPane::FolderSync] {
            let target = Target::from_message(&Message::FilesPaneChanged(pane)).unwrap();
            let message = target.resolve(&state).expect("visible pane selector");
            drop(app::update(&mut state, message));
            assert_eq!(state.files_pane, pane);
        }
        let consumed = std::cell::Cell::new(false);
        assert!(!state.accessibility.admit(queued, || {
            consumed.set(true);
            true
        }));
        assert!(
            !consumed.get(),
            "stale tree rejected before native permit consumption"
        );
        state.tab = Tab::Overview;
        assert!(Target::FilesPane(FilesPane::Send).resolve(&state).is_none());
        state.tab = Tab::Files;
        state.navigation_open = true;
        assert!(Target::FilesPane(FilesPane::Send).resolve(&state).is_none());
        assert!(state.service_runtime.is_none() && state.swarm.is_none());
    }
}

#[cfg(all(test, target_os = "linux", feature = "linux-vpn"))]
mod network_pane_admission_tests {
    use super::*;
    use crate::app::{self, Message, NetworkPane, Screen, Tab, features};

    fn rendered_error_target(state: &app::State) -> Target {
        struct Probe {
            id: Id,
            controls: Vec<(String, bool, bool)>,
            targets: Vec<Target>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(&mut self, id: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
                if id != Some(&self.id) {
                    return;
                }
                if let Some(control) = value.downcast_ref::<SemanticRoleControl>() {
                    self.controls.push((
                        control.control.label.clone(),
                        control.control.enabled,
                        control.control.activate.is_some(),
                    ));
                }
                if let Some(target @ Target::NetworkVpn(_)) = value.downcast_ref::<Target>() {
                    self.targets.push(target.clone());
                }
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut renderer = runtime
            .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ))
            .expect("existing CPU renderer");
        let mut ui = iced_runtime::UserInterface::build(
            app::view(state),
            Size::new(1100.0, 800.0),
            iced_runtime::user_interface::Cache::default(),
            &mut renderer,
        );
        let mut probe = Probe {
            id: Id::from("centeral-vpn:11:dismiss-error"),
            controls: Vec::new(),
            targets: Vec::new(),
        };
        ui.operate(&mut renderer, &mut probe);
        assert_eq!(probe.controls, [("Dismiss message".to_owned(), true, true)]);
        assert_eq!(
            probe.targets.len(),
            1,
            "one current rendered VPN error target"
        );
        probe.targets.pop().unwrap()
    }

    #[test]
    fn hidden_network_pane_targets_and_stale_tree_cannot_dispatch_actions() {
        let mut state = app::empty_fixture_state::empty_state();
        state.screen = Screen::Dashboard;
        state.tab = Tab::Tunnels;
        state.public_key = "owned-presentation-account".into();
        state.snapshot.local_public_key = state.public_key.clone();
        state.snapshot_loaded = true;
        let (tunnels, tunnel_target) = features::tunnels::error_semantic_fixture();
        let (vpn, vpn_target) = features::network_vpn::error_render_fixture();
        state.tunnels = tunnels;
        state.network_vpn = vpn;
        assert!(matches!(
            Target::Tunnels(tunnel_target.clone()).resolve(&state),
            Some(Message::Tunnels(_))
        ));
        assert!(
            Target::NetworkVpn(vpn_target.clone())
                .resolve(&state)
                .is_none()
        );
        // A previously emitted ordinary widget message is independently guarded
        // at the parent reducer, not only by accessibility target resolution.
        let vpn_message =
            features::network_vpn::resolve_semantic(&state.network_vpn, vpn_target.clone())
                .unwrap();
        assert_eq!(
            app::update(&mut state, Message::NetworkVpn(vpn_message.clone())).units(),
            0
        );
        assert!(
            features::network_vpn::resolve_semantic(&state.network_vpn, vpn_target.clone())
                .is_some()
        );
        let old_tree = state.accessibility.epoch;
        drop(app::update(
            &mut state,
            Message::NetworkPaneChanged(NetworkPane::Internet),
        ));
        assert!(
            Target::Tunnels(tunnel_target.clone())
                .resolve(&state)
                .is_none()
        );
        // Becoming visible advances the picker revision. A target or widget
        // message captured while hidden must not gain authority on showing it.
        assert!(
            Target::NetworkVpn(vpn_target.clone())
                .resolve(&state)
                .is_none()
        );
        let visible_target = rendered_error_target(&state);
        assert!(matches!(
            visible_target.clone().resolve(&state),
            Some(Message::NetworkVpn(_))
        ));
        assert_eq!(
            app::update(&mut state, Message::NetworkVpn(vpn_message)).units(),
            0
        );
        assert!(
            matches!(
                visible_target.clone().resolve(&state),
                Some(Message::NetworkVpn(_))
            ),
            "the stale ordinary message did not dismiss the current rendered error"
        );
        let tunnel_message =
            features::tunnels::resolve_semantic(&state.tunnels, tunnel_target.clone()).unwrap();
        assert_eq!(
            app::update(&mut state, Message::Tunnels(tunnel_message)).units(),
            0
        );
        assert!(
            features::tunnels::resolve_semantic(&state.tunnels, tunnel_target.clone()).is_some()
        );
        drop(app::update(
            &mut state,
            Message::NetworkPaneChanged(NetworkPane::Tunnels),
        ));
        assert!(
            visible_target.resolve(&state).is_none(),
            "hidden pane rejects its previously visible target"
        );
        let consumed = std::cell::Cell::new(false);
        assert!(!state.accessibility.admit(old_tree, || {
            consumed.set(true);
            true
        }));
        assert!(
            !consumed.get(),
            "pane ABA invalidates the old tree before permit consumption"
        );
        state.tab = Tab::Overview;
        assert!(
            Target::NetworkPane(NetworkPane::Internet)
                .resolve(&state)
                .is_none()
        );
        assert!(Target::Tunnels(tunnel_target).resolve(&state).is_none());
        assert!(Target::NetworkVpn(vpn_target).resolve(&state).is_none());
        state.tab = Tab::Tunnels;
        state.navigation_open = true;
        assert!(
            Target::NetworkPane(NetworkPane::Internet)
                .resolve(&state)
                .is_none()
        );
        assert!(features::network_vpn::is_quiescent(&state.network_vpn));
        assert!(features::tunnels::is_quiescent(&state.tunnels));
        assert!(
            state.service_runtime.is_none()
                && state.swarm.is_none()
                && state.pending_operation.is_none()
        );
    }
}
