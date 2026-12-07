//! Devices-detail controls for the retained Linux mesh owner. No automatic activation.
use super::{
    DeviceDetailsBinding, Element, Length, Message as AppMessage, Space, State as AppState,
    Subscription, Task, button, column, management, row, semantics, text,
};
#[cfg(test)]
use centeral::service::DeviceMeshReview;
use centeral::service::{
    DeviceMeshController, DeviceMeshNativeReview, DeviceMeshPhase, DeviceMeshSetReview,
    DeviceMeshSnapshot,
};
use std::future::Future;

#[derive(Default)]
pub(super) struct State {
    controller: Option<DeviceMeshController>,
    device: Option<String>,
    sequence: u64,
    poll_sequence: u64,
    poll_pending: Option<u64>,
    context: Option<(String, u64)>,
    #[cfg(test)]
    installed_routes_fixture: Option<((String, u64), super::DeviceRowRoutes)>,
    pending: Option<u64>,
    pending_stop: bool,
    review: Option<Review>,
    names_draft: bool,
    names_context: Option<(String, u64)>,
    selected_devices: Vec<String>,
    identity_details: std::collections::BTreeSet<String>,
    setup_expanded: Option<DeviceDetailsBinding>,
    setup_revision: u64,
    selection_context: Option<(String, u64)>,
    set_snapshots: Vec<DeviceMeshSnapshot>,
    set_locked: bool,
    snapshot: Option<DeviceMeshSnapshot>,
    error: Option<String>,
    cleanup_error: Option<String>,
    stopping: bool,
    retiring: bool,
    #[cfg(test)]
    render_projection: Option<RenderProjection>,
}
#[derive(Clone, Debug)]
enum Review {
    #[cfg(test)]
    Device(DeviceMeshReview),
    Set(DeviceMeshSetReview),
    Native(DeviceMeshNativeReview, bool),
}
#[derive(Clone, Copy)]
enum DisplayReview<'a> {
    #[cfg(test)]
    Device(&'a [String]),
    Set(&'a [String], &'a [String]),
    Native(bool),
}
impl<'a> DisplayReview<'a> {
    fn connection_stops(self) -> Option<&'a [String]> {
        match self {
            #[cfg(test)]
            Self::Device(stops) => Some(stops),
            Self::Set(_, stops) => Some(stops),
            Self::Native(_) => None,
        }
    }
}
#[cfg(test)]
#[derive(Clone)]
pub(super) enum RenderProjection {
    Review(Vec<String>),
    SetReview(Vec<String>, Vec<String>),
    Authorization,
    SetupFailure(&'static str),
    Cleanup,
    NativeNamesReview(bool),
    Names {
        requested: bool,
        locked: bool,
        hostname: Option<String>,
        address: Option<std::net::Ipv4Addr>,
    },
    PeerAddress {
        phase: DeviceMeshPhase,
        address: std::net::Ipv4Addr,
    },
}
#[cfg(test)]
pub(super) fn set_render_projection(
    app: &mut AppState,
    binding: &DeviceDetailsBinding,
    projection: RenderProjection,
) {
    // Presentation input only. No retained controller/review authority is minted.
    app.device_mesh.device = Some(binding.device_id.clone());
    app.device_mesh.context = Some((binding.account_id.clone(), binding.generation));
    app.device_mesh.cleanup_error = matches!(projection, RenderProjection::Cleanup).then(|| {
        "Authorization or setup did not complete. The original cleanup is still pending.".into()
    });
    app.device_mesh.render_projection = Some(projection);
}
#[cfg(test)]
pub(super) fn set_render_selection_locked(state: &mut State, locked: bool) {
    state.set_locked = locked;
}
#[cfg(test)]
pub(super) fn set_render_poll_pending(state: &mut State, pending: bool) {
    state.poll_pending = pending.then_some(1);
}
#[derive(Clone, Debug)]
pub(crate) enum Outcome {
    #[cfg(test)]
    Review(DeviceMeshReview),
    SetReview(DeviceMeshSetReview),
    Snapshots(Vec<DeviceMeshSnapshot>),
    Native(DeviceMeshNativeReview, bool),
    Snapshot(DeviceMeshSnapshot),
    Stopped,
}
type SetPollResult = (
    u64,
    u64,
    Vec<String>,
    Result<Vec<DeviceMeshSnapshot>, String>,
);

#[derive(Clone, Debug)]
pub(crate) enum Message {
    #[cfg(test)]
    Review(DeviceDetailsBinding, u64),
    ToggleSetup(DeviceDetailsBinding, u64, u64, bool),
    ToggleDevice(DeviceDetailsBinding, u64, u64, String, bool),
    ToggleIdentity(DeviceDetailsBinding, u64, u64, String),
    ClearSelection(DeviceDetailsBinding, u64, u64),
    ReviewSet(DeviceDetailsBinding, u64),
    ConfirmSet(DeviceDetailsBinding, u64),
    #[cfg(test)]
    Confirm(DeviceDetailsBinding, u64),
    ToggleNames(DeviceDetailsBinding, u64, u64, bool),
    CopyName(DeviceDetailsBinding, u64, String),
    CopyPeerAddress(DeviceDetailsBinding, u64, std::net::Ipv4Addr),
    ReviewNative(DeviceDetailsBinding, u64),
    ConfirmNative(DeviceDetailsBinding, u64),
    Cancel(DeviceDetailsBinding, u64),
    StopAll(DeviceDetailsBinding, u64),
    Refresh(DeviceDetailsBinding, u64),
    StopOwned {
        account: String,
        generation: u64,
        sequence: u64,
    },
    Tick,
    Polled(Box<(u64, u64, String, Result<DeviceMeshSnapshot, String>)>),
    SetPolled(Box<SetPollResult>),
    Finished(Box<(u64, Result<Outcome, String>)>),
}
impl Message {
    /// Close drains entered Tasks. Tick starts a new read and is unnecessary:
    /// retirement and delivered replies already drive the original Stop.
    // Keep both sides exhaustive: every new variant needs a close-delivery decision.
    #[allow(clippy::match_like_matches_macro)]
    pub(crate) fn is_close_completion(&self) -> bool {
        match self {
            Self::Polled(_) | Self::SetPolled(_) | Self::Finished(_) => true,
            Self::ToggleSetup(..)
            | Self::ToggleDevice(..)
            | Self::ToggleIdentity(..)
            | Self::ClearSelection(..)
            | Self::ReviewSet(..)
            | Self::ConfirmSet(..)
            | Self::ToggleNames(..)
            | Self::CopyName(..)
            | Self::CopyPeerAddress(..)
            | Self::ReviewNative(..)
            | Self::ConfirmNative(..)
            | Self::Cancel(..)
            | Self::StopAll(..)
            | Self::Refresh(..)
            | Self::StopOwned { .. }
            | Self::Tick => false,
            #[cfg(test)]
            Self::Review(..) | Self::Confirm(..) => false,
        }
    }
}
#[cfg(test)]
impl State {
    /// Uses the existing retained Provider and real finite Stop Task. This fixture
    /// creates no device connection, mesh store, native review or packet owner.
    pub(super) fn begin_close_stop_test(
        &mut self,
        controller: DeviceMeshController,
        account: String,
        generation: u64,
    ) -> Task<Message> {
        assert!(is_quiescent(self));
        self.controller = Some(controller);
        self.context = Some((account, generation));
        run_stop(self)
    }
}
fn binding(message: &Message) -> Option<&DeviceDetailsBinding> {
    match message {
        Message::ToggleSetup(v, _, _, _)
        | Message::ClearSelection(v, _, _)
        | Message::ToggleIdentity(v, _, _, _)
        | Message::ToggleDevice(v, _, _, _, _)
        | Message::ReviewSet(v, _)
        | Message::ConfirmSet(v, _)
        | Message::ToggleNames(v, _, _, _)
        | Message::CopyName(v, _, _)
        | Message::CopyPeerAddress(v, _, _)
        | Message::ReviewNative(v, _)
        | Message::ConfirmNative(v, _)
        | Message::Cancel(v, _)
        | Message::StopAll(v, _)
        | Message::Refresh(v, _) => Some(v),
        #[cfg(test)]
        Message::Review(v, _) | Message::Confirm(v, _) => Some(v),
        _ => None,
    }
}
fn submit(
    state: &mut State,
    future: impl Future<Output = Result<Outcome, String>> + Send + 'static,
) -> Task<Message> {
    let Some(sequence) = state.sequence.checked_add(1) else {
        state.error =
            Some("Device connection action counter exhausted; restart after cleanup".into());
        return Task::none();
    };
    state.sequence = sequence;
    state.pending = Some(sequence);
    state.pending_stop = false;
    Task::perform(future, move |result| {
        Message::Finished(Box::new((sequence, result)))
    })
}
fn run_stop(state: &mut State) -> Task<Message> {
    state.review = None;
    state.stopping = true;
    let Some(controller) = state.controller.clone() else {
        state.stopping = false;
        return Task::none();
    };
    if let Err(error) = controller.request_stop() {
        state.cleanup_error = Some(error);
    }
    if state.pending.is_some() || state.poll_pending.is_some() {
        return Task::none();
    }
    state.cleanup_error = None;
    let task = submit(state, async move {
        controller.stop().await.map(|()| Outcome::Stopped)
    });
    state.pending_stop = state.pending.is_some();
    task
}
// Presentation revisions never invalidate retained controller completions.
pub(super) fn reset_setup(state: &mut State) {
    state.setup_expanded = None;
    state.setup_revision = state.setup_revision.saturating_add(1);
}
pub(super) fn setup_expanded(state: &State, binding: &DeviceDetailsBinding) -> bool {
    state.setup_expanded.as_ref() == Some(binding)
}
pub(super) fn setup_toggle(state: &State, binding: &DeviceDetailsBinding) -> Message {
    Message::ToggleSetup(
        binding.clone(),
        state.sequence,
        state.setup_revision,
        !setup_expanded(state, binding),
    )
}
fn setup_id(binding: &DeviceDetailsBinding) -> String {
    format!(
        "device-mesh:{}:{}:{}:setup",
        binding.account_id, binding.generation, binding.device_id
    )
}
/// A new Provider clears only quiescent presentation state; it does not obtain
/// a controller, read the journal, reconnect a peer, or launch the helper.
pub(super) fn provider_started(state: &mut State) {
    reset_setup(state);
    if is_quiescent(state) {
        state.retiring = false;
        state.stopping = false;
        state.names_draft = false;
        state.names_context = None;
        state.review = None;
        state.snapshot = None;
        state.device = None;
        state.error = None;
        state.cleanup_error = None;
        state.context = None;
        state.selected_devices.clear();
        state.identity_details.clear();
        state.selection_context = None;
        state.set_snapshots.clear();
        state.set_locked = false;
    }
}
pub(super) fn retire(state: &mut State) -> Task<Message> {
    reset_setup(state);
    state.retiring = true;
    run_stop(state)
}
pub(super) fn retry_cleanup(state: &mut State) -> Task<Message> {
    run_stop(state)
}
pub(super) fn is_quiescent(state: &State) -> bool {
    state.controller.is_none() && state.pending.is_none() && state.poll_pending.is_none()
}
pub(super) fn cleanup_error(state: &State) -> Option<&str> {
    state.cleanup_error.as_deref()
}
pub(super) fn subscription(state: &State) -> Subscription<Message> {
    if state.controller.is_some() && !state.retiring {
        iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    }
}
pub(super) fn list_routes(app: &AppState) -> super::DeviceRowRoutes {
    let state = &app.device_mesh;
    if !super::request_snapshot_current(app)
        || !app.runtime_stops.is_empty()
        || app.feature_retirement.is_some()
        || state.stopping
        || state.retiring
        || state.pending_stop
        || state.cleanup_error.is_some()
    {
        return Default::default();
    }
    #[cfg(test)]
    if let Some(((account, generation), fixture)) = &state.installed_routes_fixture {
        if account == &app.public_key && *generation == app.feature_generation {
            let mut routes = fixture.clone();
            routes.retain(|device, _| selectable_device(app, device));
            return routes;
        }
        return Default::default();
    }
    let Some((account, generation)) = state.context.as_ref() else {
        return Default::default();
    };
    if account != &app.public_key || *generation != app.feature_generation {
        return Default::default();
    }
    let mut routes = state
        .controller
        .as_ref()
        .and_then(|c| c.installed_routes().ok())
        .unwrap_or_default();
    routes.retain(|device, _| selectable_device(app, device));
    routes
}

#[cfg(test)]
pub(super) fn set_route_fixture(app: &mut AppState, device: Option<String>) {
    app.device_mesh.installed_routes_fixture = device.map(|id| {
        (
            (app.public_key.clone(), app.feature_generation),
            std::collections::BTreeMap::from([(
                id,
                (
                    std::net::Ipv4Addr::new(100, 64, 3, 9),
                    Some("studio.mesh".into()),
                ),
            )]),
        )
    });
}

pub(super) fn update(app: &mut AppState, message: Message) -> Task<Message> {
    reconcile_names(app);
    if matches!(message, Message::StopOwned { .. }) {
        return if cleanup_current(app, &message) {
            run_stop(&mut app.device_mesh)
        } else {
            Task::none()
        };
    }
    if let Some(binding) = binding(&message) {
        if !action_current(app, &message)
            || !super::device_details_current(app, binding)
            || super::device_inspection::active_binding(app) != Some(binding)
            || app.feature_retirement.is_some()
            || app.logging_out
            || app.closing_window.is_some()
            || app.navigation_open
        {
            return Task::none();
        }
        if let Message::ToggleSetup(binding, _, _, expanded) = &message {
            let state = &mut app.device_mesh;
            let Some(revision) = state.setup_revision.checked_add(1) else {
                return Task::none();
            };
            state.setup_revision = revision;
            state.setup_expanded = expanded.then(|| binding.clone());
            app.accessibility.invalidate();
            // Preserve focus when the editor disappears, without entering a controller.
            return super::keyboard::focus(setup_id(binding));
        }
        if let Message::ToggleNames(binding, _, _, requested) = &message {
            let state = &mut app.device_mesh;
            let Some(sequence) = state.sequence.checked_add(1) else {
                return Task::none();
            };
            state.sequence = sequence;
            state.names_draft = *requested;
            state.names_context = Some((binding.account_id.clone(), binding.generation));
            state.review = None;
            return Task::none();
        }
        if let Message::CopyPeerAddress(binding, _, expected) = &message {
            return match observed_peer_address(app, binding) {
                Some(current) if &current == expected => {
                    iced::clipboard::write(current.to_string())
                }
                _ => Task::none(),
            };
        }
        if let Message::CopyName(binding, _, expected) = &message {
            // Re-read the original owner's configured/current admission immediately before copying.
            return match copyable_peer_name(app, binding) {
                Some(current) if &current == expected => iced::clipboard::write(current),
                _ => Task::none(),
            };
        }
        if let Message::ClearSelection(binding, _, _) = &message {
            let state = &mut app.device_mesh;
            let Some(sequence) = state.sequence.checked_add(1) else {
                return Task::none();
            };
            state.sequence = sequence;
            state.selection_context = Some((binding.account_id.clone(), binding.generation));
            state.selected_devices.clear();
            state.identity_details.clear();
            state.review = None;
            state.set_snapshots.clear();
            state.error = None;
            return Task::none();
        }
        if let Message::ToggleIdentity(binding, _, _, id) = &message {
            let devices = selected_devices(app, binding);
            let state = &mut app.device_mesh;
            let Some(sequence) = state.sequence.checked_add(1) else {
                return Task::none();
            };
            state.sequence = sequence;
            state.selected_devices = devices;
            state.selection_context = Some((binding.account_id.clone(), binding.generation));
            if !state.identity_details.remove(id) {
                state.identity_details.insert(id.clone());
            }
            return Task::none();
        }
        if let Message::ToggleDevice(binding, _, _, id, checked) = &message {
            let mut devices = selected_devices(app, binding);
            if *checked {
                devices.push(id.clone());
            } else {
                devices.retain(|value| value != id);
            }
            devices.sort();
            devices.dedup();
            let state = &mut app.device_mesh;
            let Some(sequence) = state.sequence.checked_add(1) else {
                return Task::none();
            };
            state.sequence = sequence;
            state.selection_context = Some((binding.account_id.clone(), binding.generation));
            state.selected_devices = devices;
            state.review = None;
            return Task::none();
        }
        if matches!(message, Message::ReviewSet(_, _)) {
            let devices = selected_devices(app, binding);
            app.device_mesh.selected_devices = devices;
            app.device_mesh.selection_context =
                Some((binding.account_id.clone(), binding.generation));
        }
        // The controller is obtained from the real retained runtime, never an endpoint.
        if app.device_mesh.controller.is_none() {
            let Some(runtime) = app.service_runtime.as_ref() else {
                return Task::none();
            };
            app.device_mesh.controller = Some(runtime.device_mesh_controller());
            app.device_mesh.context = Some((app.public_key.clone(), app.feature_generation));
            app.device_mesh.retiring = false;
        }
        if app.device_mesh.device.as_deref() != Some(binding.device_id.as_str()) {
            app.device_mesh.review = None;
            app.device_mesh.snapshot = None;
            app.device_mesh.device = Some(binding.device_id.clone());
        }
    }
    let current_names = super::device_inspection::active_binding(app).and_then(|binding| {
        name_choice(app, binding)
            .ok()
            .map(|choice| choice.requested)
    });
    let state = &mut app.device_mesh;
    match message {
        Message::SetPolled(value) => {
            let (poll, action, devices, result) = *value;
            if state.poll_pending != Some(poll) {
                return Task::none();
            }
            state.poll_pending = None;
            if state.stopping || state.retiring {
                return run_stop(state);
            }
            if state.sequence == action && state.selected_devices == devices {
                match result {
                    Ok(snapshots) => {
                        state.snapshot = snapshots
                            .iter()
                            .find(|s| Some(&s.device) == state.device.as_ref())
                            .cloned();
                        state.set_snapshots = snapshots;
                    }
                    Err(error) => state.error = Some(error),
                }
            }
            Task::none()
        }
        Message::Polled(value) => {
            let (poll, action, device, result) = *value;
            if state.poll_pending != Some(poll) {
                return Task::none();
            }
            state.poll_pending = None;
            if state.stopping || state.retiring {
                return run_stop(state);
            }
            if state.sequence == action && state.device.as_deref() == Some(device.as_str()) {
                match result {
                    Ok(snapshot) => state.snapshot = Some(snapshot),
                    Err(error) => state.error = Some(error),
                }
            }
            Task::none()
        }
        Message::Finished(value) => {
            let (sequence, result) = *value;
            if state.pending != Some(sequence) {
                return Task::none();
            }
            state.pending = None;
            let was_stop = std::mem::take(&mut state.pending_stop);
            match result {
                Ok(Outcome::Stopped) => {
                    state.stopping = false;
                    state.cleanup_error = None;
                    state.error = None;
                    state.snapshot = None;
                    state.controller = None;
                    state.context = None;
                    state.device = None;
                    state.names_draft = false;
                    state.names_context = None;
                    state.selected_devices.clear();
                    state.identity_details.clear();
                    state.selection_context = None;
                    state.set_snapshots.clear();
                    state.set_locked = false;
                    return Task::none();
                }
                Err(error) if was_stop => {
                    state.cleanup_error = Some(error);
                    return Task::none();
                }
                _ if state.stopping || state.retiring => return run_stop(state),
                Ok(Outcome::SetReview(review)) if state.selected_devices == review.devices() => {
                    // A recovered retained set requires an explicit joined Disconnect.
                    // Keep its impact visible, but never consume this review to replace it.
                    state.set_locked |= !review.stops_devices().is_empty();
                    state.review = Some(Review::Set(review));
                }
                Ok(Outcome::Snapshots(snapshots)) => {
                    state.snapshot = snapshots
                        .iter()
                        .find(|s| Some(&s.device) == state.device.as_ref())
                        .cloned();
                    state.set_snapshots = snapshots;
                }
                #[cfg(test)]
                Ok(Outcome::Review(review)) if state.device.as_deref() == Some(review.device()) => {
                    state.review = Some(Review::Device(review))
                }
                Ok(Outcome::Native(review, requested))
                    if state.device.as_deref() == Some(review.device())
                        && current_names == Some(requested) =>
                {
                    state.review = Some(Review::Native(review, requested))
                }
                Ok(Outcome::Snapshot(snapshot))
                    if state.device.as_deref() == Some(snapshot.device.as_str()) =>
                {
                    state.snapshot = Some(snapshot)
                }
                Ok(_) => {}
                Err(error) => state.error = Some(error),
            }
            Task::none()
        }
        Message::StopAll(_, _) => run_stop(state),
        Message::Cancel(_, _) => {
            state.review = None;
            Task::none()
        }
        Message::Tick | Message::Refresh(_, _) => {
            if state.pending.is_some()
                || state.poll_pending.is_some()
                || state.stopping
                || state.retiring
            {
                return Task::none();
            }
            let (Some(controller), Some(device)) = (state.controller.clone(), state.device.clone())
            else {
                return Task::none();
            };
            let Some(poll) = state.poll_sequence.checked_add(1) else {
                state.error = Some(
                    "Connection status counter exhausted; finish cleanup before restarting".into(),
                );
                return Task::none();
            };
            state.poll_sequence = poll;
            state.poll_pending = Some(poll);
            let action = state.sequence;
            if !state.selected_devices.is_empty() {
                let devices = state.selected_devices.clone();
                return Task::perform(
                    async move {
                        let result = controller.snapshots(&devices).await;
                        (poll, action, devices, result)
                    },
                    |result| Message::SetPolled(Box::new(result)),
                );
            }
            // Read-only polling is owned through completion but never disables controls
            // or changes their action sequence/focus every second.
            Task::perform(
                async move {
                    let result = controller.snapshot(&device).await;
                    (poll, action, device, result)
                },
                |result| Message::Polled(Box::new(result)),
            )
        }
        message => {
            if state.pending.is_some() || state.stopping || state.retiring {
                return Task::none();
            }
            let Some(controller) = state.controller.clone() else {
                return Task::none();
            };
            state.error = None;
            match message {
                Message::ReviewSet(_, _) => {
                    state.review = None;
                    let devices = state.selected_devices.clone();
                    submit(state, async move {
                        controller
                            .review_devices(&devices)
                            .await
                            .map(Outcome::SetReview)
                    })
                }
                Message::ConfirmSet(_, _) => {
                    let Some(Review::Set(review)) = state.review.take() else {
                        return Task::none();
                    };
                    if review.devices() != state.selected_devices
                        || !review.stops_devices().is_empty()
                    {
                        return Task::none();
                    }
                    // Set before the operation: failures can leave original durable work.
                    // Only an actual joined Stop clears this latch; polling cannot do so.
                    state.set_locked = true;
                    submit(state, async move {
                        controller
                            .enable_devices_reviewed(review)
                            .await
                            .map(Outcome::Snapshots)
                    })
                }
                #[cfg(test)]
                Message::Review(binding, _) => {
                    state.review = None;
                    submit(state, async move {
                        controller
                            .review_device(&binding.device_id)
                            .await
                            .map(Outcome::Review)
                    })
                }
                Message::ReviewNative(binding, _) => {
                    state.review = None;
                    let Some(requested) = current_names else {
                        return Task::none();
                    };
                    submit(state, async move {
                        let review = controller
                            .review_native_with_name_choice(&binding.device_id, requested)
                            .await?;
                        Ok(Outcome::Native(review, requested))
                    })
                }
                #[cfg(test)]
                Message::Confirm(binding, _) => {
                    let Some(Review::Device(review)) = state.review.take() else {
                        return Task::none();
                    };
                    if review.device() != binding.device_id {
                        return Task::none();
                    }
                    state.set_locked = true;
                    submit(state, async move {
                        controller
                            .enable_reviewed(review)
                            .await
                            .map(Outcome::Snapshot)
                    })
                }
                Message::ConfirmNative(binding, _) => {
                    let Some(Review::Native(review, requested)) = state.review.take() else {
                        return Task::none();
                    };
                    if review.device() != binding.device_id {
                        return Task::none();
                    }
                    if current_names != Some(requested) {
                        return Task::none();
                    }
                    submit(state, async move {
                        controller
                            .start_native_reviewed(review)
                            .await
                            .map(Outcome::Snapshot)
                    })
                }
                _ => Task::none(),
            }
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NameChoice {
    requested: bool,
    locked: bool,
}
fn choice_from_mode(draft: bool, mode: Option<bool>) -> NameChoice {
    NameChoice {
        requested: mode.unwrap_or(draft),
        locked: mode.is_some(),
    }
}
fn name_choice(app: &AppState, binding: &DeviceDetailsBinding) -> Result<NameChoice, String> {
    let state = &app.device_mesh;
    let context = (binding.account_id.clone(), binding.generation);
    let draft = state.names_context.as_ref() == Some(&context) && state.names_draft;
    let mode = if let Some(controller) = &state.controller {
        if state.context.as_ref() != Some(&context) {
            return Err("Disconnect the original account's device connections first".into());
        }
        controller.native_device_names_requested()?
    } else if let Some(runtime) = &app.service_runtime {
        runtime
            .device_mesh_controller()
            .native_device_names_requested()?
    } else {
        None
    };
    Ok(choice_from_mode(draft, mode))
}
fn reconcile_names(app: &mut AppState) {
    let context = (app.public_key.clone(), app.feature_generation);
    if app
        .device_mesh
        .names_context
        .as_ref()
        .is_some_and(|saved| saved != &context)
    {
        app.device_mesh.names_draft = false;
        app.device_mesh.names_context = None;
    }
    let invalid = match (
        &app.device_mesh.review,
        super::device_inspection::active_binding(app),
    ) {
        (Some(Review::Native(_, requested)), Some(binding)) => {
            !name_choice(app, binding).is_ok_and(|choice| choice.requested == *requested)
        }
        (Some(Review::Native(_, _)), _) => true,
        _ => false,
    };
    if invalid {
        app.device_mesh.review = None;
    }
}
fn address_controller<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
) -> Option<&'a DeviceMeshController> {
    let state = &app.device_mesh;
    if state.context.as_ref() != Some(&(binding.account_id.clone(), binding.generation))
        || state.device.as_deref() != Some(binding.device_id.as_str())
        || !super::device_details_current(app, binding)
        || state.stopping
        || state.retiring
        || state.pending.is_some()
        || state.cleanup_error.is_some()
        || app.feature_retirement.is_some()
        || app.logging_out
        || app.closing_window.is_some()
    {
        return None;
    }
    state.controller.as_ref()
}
fn observed_name(app: &AppState, binding: &DeviceDetailsBinding) -> Result<Option<String>, String> {
    match address_controller(app, binding) {
        Some(controller) => controller.resolved_device_name(&binding.device_id),
        None => Ok(None),
    }
}
fn observed_peer_address(
    app: &AppState,
    binding: &DeviceDetailsBinding,
) -> Option<std::net::Ipv4Addr> {
    address_controller(app, binding)?
        .installed_peer_address(&binding.device_id)
        .ok()
        .flatten()
}
fn copyable_peer_name(app: &AppState, binding: &DeviceDetailsBinding) -> Option<String> {
    let hostname = observed_name(app, binding).ok().flatten()?;
    observed_peer_address(app, binding)?;
    Some(hostname)
}
fn connection_address_view<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
    wide_browser: bool,
) -> Option<Element<'a, AppMessage>> {
    let state = &app.device_mesh;
    // The visible values also establish the local-route status for this frame.
    // Each copy action still rechecks its live owner and exact value on activation.
    let hostname = observed_name(app, binding).ok().flatten();
    let address = observed_peer_address(app, binding);
    #[cfg(test)]
    let (hostname, address) = match &state.render_projection {
        Some(RenderProjection::Names {
            hostname, address, ..
        }) => (hostname.clone(), *address),
        Some(RenderProjection::PeerAddress {
            phase: DeviceMeshPhase::LocalPeerInstalled,
            address,
        }) => (None, Some(*address)),
        _ => (hostname, address),
    };
    let address = address?;
    let copy_address = Message::CopyPeerAddress(binding.clone(), state.sequence, address);
    // Both actions share binding/sequence admission here, and recheck their
    // own exact value and live lease when activated.
    let copy_enabled = action_current_with_copy(app, &copy_address, |_| true);
    #[cfg(test)]
    let copy_enabled = copy_enabled
        || matches!(
            state.render_projection,
            Some(RenderProjection::Names { .. })
                | Some(RenderProjection::PeerAddress {
                    phase: DeviceMeshPhase::LocalPeerInstalled,
                    ..
                })
        );
    if !copy_enabled {
        return None;
    }
    let address_row =
        |label, value: String, suffix, copy_label, action| -> Element<'a, AppMessage> {
            let is_hostname = matches!(&action, Message::CopyName(..));
            let copy = control(app, binding, suffix, copy_label, Some(action));
            if wide_browser && is_hostname {
                // An installed hostname can span several lines. Give the value the full
                // inspector width, then align its Copy action with the IPv4 action.
                column![
                    text(value)
                        .size(13)
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    row![
                        text(label)
                            .size(12)
                            .style(super::muted_text_style)
                            .width(Length::Fill),
                        copy
                    ]
                    .spacing(12)
                    .width(Length::Fill)
                    .align_y(iced::alignment::Vertical::Center),
                ]
                .spacing(3)
                .into()
            } else if wide_browser {
                row![
                    column![
                        text(value)
                            .size(16)
                            .width(Length::Fill)
                            .wrapping(text::Wrapping::WordOrGlyph),
                        text(label).size(12).style(super::muted_text_style),
                    ]
                    .spacing(3)
                    .width(Length::Fill),
                    copy,
                ]
                .spacing(12)
                .width(Length::Fill)
                .align_y(iced::alignment::Vertical::Center)
                .into()
            } else {
                column![
                    row![text(label).size(14), copy]
                        .spacing(8)
                        .align_y(iced::alignment::Vertical::Center)
                        .wrap(),
                    text(value)
                        .size(13)
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph),
                ]
                .spacing(4)
                .into()
            }
        };
    // Keep the IPv4 control in the same slot when the DNS row appears or disappears.
    let mut rows = column![address_row(
        "IPv4 address",
        address.to_string(),
        "copy-connection-address",
        "Copy IPv4 address",
        copy_address,
    )]
    .spacing(8);
    if let Some(hostname) = hostname {
        let copy_hostname = Message::CopyName(binding.clone(), state.sequence, hostname.clone());
        rows = rows.push(address_row(
            "Hostname",
            hostname,
            "copy-connection-hostname",
            "Copy hostname",
            copy_hostname,
        ));
    }
    Some(rows.into())
}
fn names_view<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
    editing: bool,
) -> Element<'a, AppMessage> {
    let state = &app.device_mesh;
    let choice = name_choice(app, binding);
    let observed = observed_name(app, binding);
    #[cfg(test)]
    let (choice, observed) = match &state.render_projection {
        Some(RenderProjection::Names {
            requested,
            locked,
            hostname,
            ..
        }) => (
            Ok(NameChoice {
                requested: *requested,
                locked: *locked,
            }),
            Ok(hostname.clone()),
        ),
        _ => (choice, observed),
    };
    let checked = choice.as_ref().is_ok_and(|choice| choice.requested);
    let candidate = Message::ToggleNames(
        binding.clone(),
        state.sequence,
        state.setup_revision,
        !checked,
    );
    let editable =
        choice.as_ref().is_ok_and(|choice| !choice.locked) && action_current(app, &candidate);
    let action = editable.then_some(AppMessage::DeviceMesh(candidate));
    let toggle_binding = binding.clone();
    let sequence = state.sequence;
    let revision = state.setup_revision;
    let editor = column![management::control(app,
        format!("device-mesh:{}:{}:{}:device-names", binding.account_id, binding.generation, binding.device_id),
        "Use device names on this computer".into(), semantics::Metadata {
            role: iced_winit::accessibility::ControlRole::CheckBox,
            toggled: Some(checked), ..semantics::Metadata::button()
        }, action,
        iced::widget::checkbox(checked).label("Use device names on this computer")
            .on_toggle_maybe(editable.then_some(move |checked| AppMessage::DeviceMesh(
                Message::ToggleNames(toggle_binding.clone(), sequence, revision, checked))))),
        text("Optional for IP networking. Local DNS covers this account's Centeral device names; unrelated DNS and your Internet route stay unchanged. The system helper may ask for authorization.")
            .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph),
    ].spacing(8).width(Length::Fill);
    if editing {
        return editor.into();
    }
    if !setup_expanded(state, binding)
        && matches!(
            (&choice, &observed),
            (
                Ok(NameChoice {
                    requested: false,
                    locked: false
                }),
                Ok(None)
            )
        )
    {
        return Space::new().height(0).into();
    }
    let mut body = column![].spacing(8).width(Length::Fill);
    if let Ok(choice) = &choice {
        let summary = match (choice.requested, choice.locked) {
            (true, true) => "Device names: requested for current IP connections",
            (false, true) => "Device names: off for current IP connections",
            (true, false) => "Device names: requested for the next IP setup",
            (false, false) => "Device names: off",
        };
        body = body.push(
            text(summary)
                .size(13)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    match &choice {
        Ok(choice) if choice.locked => {
            body = body.push(text("This setting belongs to the current IP connections. Disconnect all devices, wait for disconnection to finish, then review again to change it.")
                .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph));
        }
        Err(error) => {
            body = body.push(
                text(format!("Device name settings unavailable: {error}"))
                    .size(13)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        _ => {}
    }
    match observed {
        Ok(Some(_)) => {},
        Err(error) => body = body.push(text(format!("Device name unavailable: {error}"))
            .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph)),
        Ok(None) if checked => body = body.push(text("Hostname unavailable until local DNS setup succeeds and this device's IP connection is active.")
            .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph)),
        _ => {},
    }
    body.into()
}

fn phase_label(phase: &DeviceMeshPhase) -> &'static str {
    match phase {
        DeviceMeshPhase::Idle => "Not connected",
        DeviceMeshPhase::SavedOperation => "Saved connection needs cleanup before reconnecting",
        DeviceMeshPhase::WaitingSession => "Waiting for the other device to enable its connection",
        DeviceMeshPhase::Negotiating => "Negotiating the device connection",
        DeviceMeshPhase::NegotiatedNoNative => {
            "Device connection negotiated. Local IP networking is not enabled"
        }
        DeviceMeshPhase::ConsentAndSetup => "Waiting for authorization or setup",
        DeviceMeshPhase::HostOwned => "Device route setup is not complete",
        DeviceMeshPhase::LocalPeerInstalled => {
            "Local device route installed. The other device must also enable IP networking"
        }
        DeviceMeshPhase::Stopping => "Stopping device connections",
        DeviceMeshPhase::CleanupPending => "Cleanup remains pending",
        DeviceMeshPhase::Closed => "Device connection closed",
        _ => "Device connection status unavailable",
    }
}
fn control<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
    suffix: &str,
    label: &str,
    action: Option<Message>,
) -> Element<'a, AppMessage> {
    let action = action.map(AppMessage::DeviceMesh);
    let widget = button(text(label.to_owned()).wrapping(text::Wrapping::WordOrGlyph))
        .padding([8, 12])
        .on_press_maybe(action.clone());
    let widget = match suffix {
        "clear-selection" => widget.style(button::text),
        "refresh" | "copy-connection-address" | "copy-connection-hostname" => {
            widget.style(super::subtle_button_style)
        }
        "review" | "native-review" => widget.style(super::primary_button_style),
        _ => widget,
    };
    management::control(
        app,
        format!(
            "device-mesh:{}:{}:{}:{suffix}",
            binding.account_id, binding.generation, binding.device_id
        ),
        if suffix == "refresh" {
            "Refresh IP networking status".into()
        } else {
            label.into()
        },
        semantics::Metadata::button(),
        action.clone(),
        widget,
    )
}
pub(super) fn stopped_device_name<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
    id: &str,
) -> Option<&'a str> {
    if !super::request_snapshot_current(app)
        || app.public_key != binding.account_id
        || app.feature_generation != binding.generation
    {
        return None;
    }
    let mut matches = app.snapshot.devices.iter().filter(|device| device.id == id);
    let device = matches.next()?;
    (matches.next().is_none() && !device.name.trim().is_empty()).then_some(device.name.as_str())
}

fn selectable_device(app: &AppState, id: &str) -> bool {
    super::request_snapshot_current(app)
        && app
            .snapshot
            .devices
            .iter()
            .filter(|device| device.id == id)
            .count()
            == 1
        && app
            .snapshot
            .devices
            .iter()
            .any(|device| device.id == id && !device.current && !device.revoked)
}
fn selected_devices(app: &AppState, binding: &DeviceDetailsBinding) -> Vec<String> {
    if app.device_mesh.selection_context.as_ref()
        == Some(&(binding.account_id.clone(), binding.generation))
    {
        app.device_mesh.selected_devices.clone()
    } else {
        vec![binding.device_id.clone()]
    }
}
fn selection_summary(app: &AppState, binding: &DeviceDetailsBinding, devices: &[String]) -> String {
    let names = devices
        .iter()
        .take(2)
        .map(|id| {
            if !selectable_device(app, id) {
                return format!("Unavailable device ({})", super::short_key(id));
            }
            let Some(name) = stopped_device_name(app, binding, id) else {
                return format!("Unnamed device ({})", super::short_key(id));
            };
            let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut characters = normalized.chars();
            let mut preview: String = characters.by_ref().take(32).collect();
            if characters.next().is_some() {
                preview.push('…');
            }
            preview
        })
        .collect::<Vec<_>>()
        .join(", ");
    let more = if devices.len() > 2 {
        format!("; +{} more (open setup to view all)", devices.len() - 2)
    } else {
        String::new()
    };
    format!(
        "Selected for connection ({}): {}{more}",
        devices.len(),
        if names.is_empty() { "None" } else { &names }
    )
}
fn selection_resettable(state: &State) -> bool {
    !state.set_locked
        && !state.stopping
        && !state.retiring
        && state.pending.is_none()
        && state.snapshot.as_ref().is_none_or(|s| {
            s.active_devices.is_empty()
                && matches!(s.phase, DeviceMeshPhase::Idle | DeviceMeshPhase::Closed)
        })
        && state.set_snapshots.iter().all(|s| {
            s.active_devices.is_empty()
                && matches!(s.phase, DeviceMeshPhase::Idle | DeviceMeshPhase::Closed)
        })
}
fn selection_editable(state: &State) -> bool {
    selection_resettable(state) && state.review.is_none()
}
fn selection_current(app: &AppState, binding: &DeviceDetailsBinding) -> bool {
    let devices = selected_devices(app, binding);
    !devices.is_empty()
        && devices.len() <= 32
        && devices.windows(2).all(|pair| pair[0] < pair[1])
        && devices.iter().all(|id| selectable_device(app, id))
}

pub(super) fn view<'a>(
    app: &'a AppState,
    binding: &DeviceDetailsBinding,
    wide_browser: bool,
) -> Element<'a, AppMessage> {
    let state = &app.device_mesh;
    let selected = state.device.as_deref() == Some(binding.device_id.as_str());
    let snapshot = selected.then_some(state.snapshot.as_ref()).flatten();
    let busy = state.pending.is_some()
        || state.stopping
        || state.retiring
        || app.service_runtime.is_none();
    let display_review = state
        .review
        .as_ref()
        .filter(|review| match review {
            Review::Set(review) => {
                selection_current(app, binding)
                    && state.context.as_ref()
                        == Some(&(binding.account_id.clone(), binding.generation))
                    && review.devices() == state.selected_devices
            }
            _ => true,
        })
        .map(|review| match review {
            #[cfg(test)]
            Review::Device(review) => DisplayReview::Device(review.stops_devices()),
            Review::Set(review) => DisplayReview::Set(review.devices(), review.stops_devices()),
            Review::Native(_, requested) => DisplayReview::Native(*requested),
        });
    #[cfg(test)]
    let display_review = match state.render_projection.as_ref() {
        Some(RenderProjection::Review(stops)) => Some(DisplayReview::Device(stops)),
        Some(RenderProjection::SetReview(devices, stops)) => {
            Some(DisplayReview::Set(devices, stops))
        }
        Some(RenderProjection::NativeNamesReview(requested)) => {
            Some(DisplayReview::Native(*requested))
        }
        _ => display_review,
    };
    let phase = snapshot.map(|snapshot| &snapshot.phase);
    #[cfg(test)]
    let phase = match state.render_projection.as_ref() {
        Some(RenderProjection::Authorization) => Some(&DeviceMeshPhase::ConsentAndSetup),
        Some(RenderProjection::SetupFailure(_)) => Some(&DeviceMeshPhase::SavedOperation),
        Some(RenderProjection::Cleanup) => Some(&DeviceMeshPhase::CleanupPending),
        // Keep the cached phase absent in the installed-endpoint fixture.
        // The displayed address itself must establish the inspector status.
        Some(RenderProjection::PeerAddress { phase, .. })
            if *phase != DeviceMeshPhase::LocalPeerInstalled =>
        {
            Some(phase)
        }
        _ => phase,
    };
    let cleanup_phase = matches!(
        phase,
        Some(
            DeviceMeshPhase::Stopping
                | DeviceMeshPhase::CleanupPending
                | DeviceMeshPhase::SavedOperation
        )
    );
    let connection_address =
        if display_review.is_none() && !state.stopping && !state.retiring && !cleanup_phase {
            connection_address_view(app, binding, wide_browser)
        } else {
            None
        };
    let label = if state.stopping {
        "Stopping device connections"
    } else if connection_address.is_some() {
        phase_label(&DeviceMeshPhase::LocalPeerInstalled)
    } else {
        phase.map_or("IP route status not checked", phase_label)
    };
    let mut body = column![
        text("IP networking").size(16),
        management::guidance(
            "device-mesh-status",
            label.into(),
            text(label)
                .size(15)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
        )
    ]
    .spacing(8);
    if let Some(address) = connection_address {
        body = body.push(address);
    }
    let devices = selected_devices(app, binding);
    let expanded = setup_expanded(state, binding) && display_review.is_none();
    let inspected_singleton = !expanded
        && display_review.is_none()
        && state.review.is_none()
        && super::device_details_current(app, binding)
        && super::device_inspection::active_binding(app) == Some(binding)
        && devices.len() == 1
        && devices[0] == binding.device_id
        && selectable_device(app, &binding.device_id);
    // Keep the selection slot stable when setup opens. A different or broader
    // selection still needs its explicit scope even in a single-device inspector.
    let selection: Element<'_, AppMessage> = if inspected_singleton {
        Space::new().height(0).into()
    } else {
        text(selection_summary(app, binding, &devices))
            .size(13)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
            .into()
    };
    body = body.push(selection);
    let idle_setup =
        phase.is_none_or(|phase| matches!(phase, DeviceMeshPhase::Idle | DeviceMeshPhase::Closed));
    let can_edit_selection = selection_editable(state);
    let review_available = !busy && can_edit_selection && selection_current(app, binding);
    let compact_idle_actions =
        inspected_singleton && idle_setup && can_edit_selection && !review_available;
    let refresh = |label: &str| {
        control(
            app,
            binding,
            "refresh",
            label,
            (!busy).then(|| Message::Refresh(binding.clone(), state.sequence)),
        )
    };
    let toggle = setup_toggle(state, binding);
    let action = (display_review.is_none() && action_current(app, &toggle))
        .then_some(AppMessage::DeviceMesh(toggle));
    let setup = management::control(
        app,
        setup_id(binding),
        "Edit connection setup".into(),
        semantics::Metadata::menu(expanded),
        action.clone(),
        button(text(if expanded {
            "Hide connection setup"
        } else {
            "Edit connection setup"
        }))
        .padding([8, 12])
        .style(super::subtle_button_style)
        .on_press_maybe(action),
    );
    body = if compact_idle_actions {
        body.push(row![setup, refresh("Refresh status")].spacing(8).wrap())
    } else {
        body.push(setup)
    };
    // Keep one stable editor slot so hiding it cannot shift live status/control state.
    let mut editor = column![].spacing(8).width(Length::Fill);
    if expanded && display_review.is_none() {
        editor = editor
            .push(text("Devices to connect together").size(16))
            .push(
                text("Review applies to all selected devices.")
                    .size(13)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        for device in app
            .snapshot
            .devices
            .iter()
            .filter(|device| selectable_device(app, &device.id))
        {
            let checked = devices.contains(&device.id);
            let id = device.id.clone();
            let candidate = Message::ToggleDevice(
                binding.clone(),
                state.sequence,
                state.setup_revision,
                id.clone(),
                !checked,
            );
            let row_editable = action_current(app, &candidate);
            let action = row_editable.then_some(candidate);
            let ui_action = action.clone().map(AppMessage::DeviceMesh);
            let toggle_binding = binding.clone();
            let sequence = state.sequence;
            let revision = state.setup_revision;
            let label = if device.name.trim().is_empty() {
                device.id.as_str()
            } else {
                device.name.as_str()
            };
            editor = editor.push(management::control(
                app,
                format!(
                    "device-mesh:{}:{}:{}:select:{}",
                    binding.account_id, binding.generation, binding.device_id, id
                ),
                label.to_owned(),
                semantics::Metadata {
                    role: iced_winit::accessibility::ControlRole::CheckBox,
                    toggled: Some(checked),
                    ..semantics::Metadata::button()
                },
                ui_action,
                iced::widget::checkbox(checked)
                    .label(label.to_owned())
                    .on_toggle_maybe(row_editable.then_some(move |checked| {
                        AppMessage::DeviceMesh(Message::ToggleDevice(
                            toggle_binding.clone(),
                            sequence,
                            revision,
                            id.clone(),
                            checked,
                        ))
                    })),
            ));
            let expanded = state.selection_context.as_ref()
                == Some(&(binding.account_id.clone(), binding.generation))
                && state.identity_details.contains(&device.id);
            let identity_message = Message::ToggleIdentity(
                binding.clone(),
                state.sequence,
                state.setup_revision,
                device.id.clone(),
            );
            let identity_action = action_current(app, &identity_message)
                .then_some(AppMessage::DeviceMesh(identity_message));
            editor = editor.push(management::control(
                app,
                format!(
                    "device-mesh:{}:{}:{}:identity:{}",
                    binding.account_id, binding.generation, binding.device_id, device.id
                ),
                format!("Identity details for {}", label),
                semantics::Metadata::menu(expanded),
                identity_action.clone(),
                button(text(if expanded {
                    "Hide identity details"
                } else {
                    "Identity details"
                }))
                .style(button::text)
                .padding([8, 12])
                .on_press_maybe(identity_action),
            ));
            if expanded {
                editor = editor.push(
                    text(device.id.clone())
                        .size(12)
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
        }
        if !devices.is_empty() {
            let clear =
                Message::ClearSelection(binding.clone(), state.sequence, state.setup_revision);
            editor = editor.push(control(
                app,
                binding,
                "clear-selection",
                "Clear selection",
                action_current(app, &clear).then_some(clear),
            ));
        }
        editor = editor.push(names_view(app, binding, true));
    }
    body = body.push(editor);
    if display_review.is_none() && !selection_editable(state) {
        body = body.push(text("Disconnect all devices before changing this selection. Review the new selection after disconnection finishes.")
            .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph));
    }
    if !state.set_snapshots.is_empty()
        && state.context.as_ref() == Some(&(binding.account_id.clone(), binding.generation))
    {
        body = body.push(text("Connection progress").size(16));
        for peer in &state.set_snapshots {
            if let Some(name) = stopped_device_name(app, binding, &peer.device) {
                body = body.push(
                    text(name)
                        .size(14)
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            body = body.push(
                text(peer.device.clone())
                    .size(12)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
            body = body.push(
                text(phase_label(&peer.phase))
                    .size(13)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
    }
    if let Some(snapshot) = snapshot {
        if let (Some(local), Some(peer)) = (&snapshot.local_address, &snapshot.peer_address) {
            body =
                body.push(text(format!("This device: {local}\nSelected device: {peer}")).size(12));
        }
        if snapshot.unknown_deliveries != 0 {
            body = body.push(
                text(format!(
                    "{} packet writes had an unknown delivery outcome",
                    snapshot.unknown_deliveries
                ))
                .size(12),
            );
        }
    }
    let snapshot_error = snapshot.and_then(|snapshot| snapshot.error.as_deref());
    #[cfg(test)]
    let snapshot_error = match state.render_projection.as_ref() {
        Some(RenderProjection::SetupFailure(error)) if selected => Some(*error),
        _ => snapshot_error,
    };
    if let Some(error) = snapshot_error {
        body = body.push(text(error).size(12).wrapping(text::Wrapping::WordOrGlyph));
    }
    if let Some(error) = state.cleanup_error.as_ref().or(state.error.as_ref()) {
        body = body.push(text(error).size(12).wrapping(text::Wrapping::WordOrGlyph));
    }
    if selected {
        match display_review.map(|review| (review, review.connection_stops())) {
            Some((_, Some(stops))) => {
                if let Some(DisplayReview::Set(devices, _)) = display_review {
                    body = body.push(text("Devices to connect").size(16));
                    for id in devices {
                        if let Some(name) = stopped_device_name(app, binding, id) {
                            body = body.push(
                                text(name)
                                    .size(14)
                                    .width(Length::Fill)
                                    .wrapping(text::Wrapping::WordOrGlyph),
                            );
                        }
                        body = body.push(
                            text(id)
                                .size(13)
                                .width(Length::Fill)
                                .wrapping(text::Wrapping::WordOrGlyph),
                        );
                    }
                }
                body = body.push(text("Allow encrypted connections with the reviewed devices in your account. Enable the connection on each other device too. IP networking requires a separate authorization step. Nothing reconnects automatically after restart.").size(13).wrapping(text::Wrapping::WordOrGlyph));
                if !stops.is_empty() {
                    let mut impact = column![
                        text("Connections that will close").size(16),
                        text("Changing the saved policy will stop ALL current device connections listed below before connecting the reviewed selection:")
                            .size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph),
                    ].spacing(8).width(Length::Fill);
                    for id in stops {
                        let mut device = column![].spacing(2).width(Length::Fill);
                        if let Some(name) = stopped_device_name(app, binding, id) {
                            device = device.push(
                                text(name)
                                    .size(14)
                                    .width(Length::Fill)
                                    .wrapping(text::Wrapping::WordOrGlyph),
                            );
                        }
                        device = device.push(
                            text(id)
                                .size(13)
                                .width(Length::Fill)
                                .wrapping(text::Wrapping::WordOrGlyph),
                        );
                        impact = impact.push(device);
                    }
                    body = body.push(impact);
                }
                body = body.push(
                    row![
                        control(
                            app,
                            binding,
                            "confirm",
                            "Confirm connection",
                            (!busy && !matches!(display_review, Some(DisplayReview::Set(_, stops)) if !stops.is_empty())).then(|| {
                                #[cfg(test)]
                                if matches!(display_review, Some(DisplayReview::Device(_))) {
                                    return Message::Confirm(binding.clone(), state.sequence);
                                }
                                Message::ConfirmSet(binding.clone(), state.sequence)
                            })
                        ),
                        control(
                            app,
                            binding,
                            "cancel",
                            "Cancel",
                            Some(Message::Cancel(binding.clone(), state.sequence))
                        )
                    ]
                    .spacing(8),
                );
            }
            Some((DisplayReview::Native(requested), None)) => {
                body = body.push(text("Enable local IP networking for this connection using the installed system helper. The system may ask for authorization. This adds only the two device addresses and the selected device route; your Internet route stays unchanged. The other device needs its own authorization.").size(13).wrapping(text::Wrapping::WordOrGlyph));
                body = body.push(text(if requested {
                    "Device names: requested for this computer. Use local DNS for this account's Centeral device names, including other authorized peers on the same host. Unrelated DNS stays unchanged. Names become available only after setup succeeds. Disconnect all devices before changing this setting."
                } else {
                    "Device names: off. This setup does not change DNS. Disconnect all devices before enabling names on an existing IP connection."
                }).size(13).width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph));
                body = body.push(
                    row![
                        control(
                            app,
                            binding,
                            "native-confirm",
                            "Authorize and set up",
                            action_current(
                                app,
                                &Message::ConfirmNative(binding.clone(), state.sequence)
                            )
                            .then(|| Message::ConfirmNative(binding.clone(), state.sequence))
                        ),
                        control(
                            app,
                            binding,
                            "cancel",
                            "Cancel",
                            Some(Message::Cancel(binding.clone(), state.sequence))
                        )
                    ]
                    .spacing(8),
                );
            }
            _ => {}
        }
    }
    if !selected || display_review.is_none() {
        body = body.push(names_view(app, binding, false));
        if !compact_idle_actions {
            let mut actions = row![].spacing(8).width(Length::Fill);
            if snapshot
                .is_some_and(|snapshot| snapshot.phase == DeviceMeshPhase::NegotiatedNoNative)
            {
                actions = actions.push(control(
                    app,
                    binding,
                    "native-review",
                    "Enable IP networking…",
                    action_current(app, &Message::ReviewNative(binding.clone(), state.sequence))
                        .then(|| Message::ReviewNative(binding.clone(), state.sequence)),
                ));
            } else if snapshot.is_none_or(|snapshot| {
                matches!(
                    snapshot.phase,
                    DeviceMeshPhase::Idle | DeviceMeshPhase::Closed
                )
            }) {
                let review_label = if inspected_singleton {
                    "Review connection".to_owned()
                } else {
                    format!("Review selected devices ({})", devices.len())
                };
                let review_action =
                    review_available.then(|| Message::ReviewSet(binding.clone(), state.sequence));
                if idle_setup && can_edit_selection && !expanded && review_action.is_none() {
                    // Keep Refresh in the same slot when unavailable setup is expanded.
                    actions = actions.spacing(0).push(Space::new().width(0).height(0));
                } else {
                    actions = actions.push(control(
                        app,
                        binding,
                        "review",
                        &review_label,
                        review_action,
                    ));
                }
            }
            actions = actions.push(refresh("Refresh IP networking status"));
            body = body.push(actions.wrap());
        }
    }
    if state.controller.is_some() {
        let label = if state.cleanup_error.is_some() {
            "Retry disconnecting all devices"
        } else {
            "Disconnect all devices"
        };
        body = body.push(control(
            app,
            binding,
            "stop",
            label,
            Some(Message::StopAll(binding.clone(), state.sequence)),
        ));
    }
    body.into()
}

#[derive(Clone, Debug)]
pub(super) struct SemanticTarget(Message);
pub(super) fn semantic_target(message: &Message) -> Option<SemanticTarget> {
    (binding(message).is_some() || matches!(message, Message::StopOwned { .. }))
        .then(|| SemanticTarget(message.clone()))
}
pub(super) fn resolve_semantic(app: &AppState, target: SemanticTarget) -> Option<Message> {
    (if matches!(target.0, Message::StopOwned { .. }) {
        cleanup_current(app, &target.0)
    } else {
        action_current(app, &target.0)
    })
    .then_some(target.0)
}
fn action_current(app: &AppState, message: &Message) -> bool {
    action_current_with_copy(app, message, |binding| match message {
        Message::CopyPeerAddress(_, _, expected) => {
            observed_peer_address(app, binding).as_ref() == Some(expected)
        }
        Message::CopyName(_, _, expected) => {
            copyable_peer_name(app, binding).as_ref() == Some(expected)
        }
        _ => false,
    })
}
fn action_current_with_copy(
    app: &AppState,
    message: &Message,
    verify_copy: impl FnOnce(&DeviceDetailsBinding) -> bool,
) -> bool {
    let Some(binding) = binding(message) else {
        return false;
    };
    if !super::device_details_current(app, binding)
        || super::device_inspection::active_binding(app) != Some(binding)
        || app.feature_retirement.is_some()
        || app.logging_out
        || app.closing_window.is_some()
        || app.navigation_open
    {
        return false;
    }
    let sequence = match message {
        Message::ToggleSetup(_, n, _, _)
        | Message::ClearSelection(_, n, _)
        | Message::ToggleIdentity(_, n, _, _)
        | Message::ToggleDevice(_, n, _, _, _)
        | Message::ReviewSet(_, n)
        | Message::ConfirmSet(_, n)
        | Message::ToggleNames(_, n, _, _)
        | Message::CopyName(_, n, _)
        | Message::CopyPeerAddress(_, n, _)
        | Message::ReviewNative(_, n)
        | Message::ConfirmNative(_, n)
        | Message::Cancel(_, n)
        | Message::StopAll(_, n)
        | Message::Refresh(_, n) => *n,
        #[cfg(test)]
        Message::Review(_, n) | Message::Confirm(_, n) => *n,
        _ => return false,
    };
    let state = &app.device_mesh;
    if sequence != state.sequence
        || state.retiring
        || app
            .snapshot
            .devices
            .iter()
            .any(|device| device.id == binding.device_id && device.current)
        || (app.service_runtime.is_none()
            && !matches!(
                message,
                Message::ToggleSetup(..)
                    | Message::StopAll(_, _)
                    | Message::Cancel(_, _)
                    | Message::ToggleDevice(..)
                    | Message::ToggleIdentity(..)
                    | Message::ClearSelection(..)
                    | Message::ToggleNames(..)
            ))
    {
        return false;
    }
    let editor_revision = match message {
        Message::ToggleDevice(_, _, revision, _, _)
        | Message::ToggleIdentity(_, _, revision, _)
        | Message::ClearSelection(_, _, revision)
        | Message::ToggleNames(_, _, revision, _) => Some(*revision),
        _ => None,
    };
    if editor_revision.is_some_and(|revision| {
        revision != state.setup_revision
            || !setup_expanded(state, binding)
            || state.review.is_some()
    }) {
        return false;
    }
    let selected = state.device.as_deref() == Some(binding.device_id.as_str());
    let snapshot = selected.then_some(state.snapshot.as_ref()).flatten();
    let busy = state.pending.is_some() || state.stopping;
    match message {
        Message::ToggleSetup(_, _, revision, expanded) => {
            state.review.is_none()
                && *revision == state.setup_revision
                && *revision < u64::MAX
                && *expanded != setup_expanded(state, binding)
        }
        Message::StopAll(_, _) => state.controller.is_some(),
        Message::ToggleNames(_, _, _, requested) => {
            !busy
                && state.review.is_none()
                && name_choice(app, binding)
                    .is_ok_and(|choice| !choice.locked && choice.requested != *requested)
        }
        Message::CopyPeerAddress(..) | Message::CopyName(..) => {
            !busy && selected && state.review.is_none() && verify_copy(binding)
        }
        Message::ClearSelection(_, _, _) => selection_resettable(state),
        Message::ToggleIdentity(_, _, _, id) => selectable_device(app, id),
        Message::ToggleDevice(_, _, _, id, checked) => {
            selection_editable(state)
                && selectable_device(app, id)
                && (!checked || selected_devices(app, binding).len() < 32)
                && selected_devices(app, binding).contains(id) != *checked
        }
        Message::ReviewSet(_, _) => selection_editable(state) && selection_current(app, binding),
        Message::ConfirmSet(_, _) => {
            !busy
                && selected
                && selection_current(app, binding)
                && matches!(&state.review, Some(Review::Set(review)) if review.devices() == state.selected_devices && review.stops_devices().is_empty())
        }
        Message::Cancel(_, _) => selected && state.review.is_some(),
        #[cfg(test)]
        Message::Review(_, _) => {
            !busy
                && (!selected || state.review.is_none())
                && snapshot.is_none_or(|s| {
                    matches!(s.phase, DeviceMeshPhase::Idle | DeviceMeshPhase::Closed)
                })
        }
        Message::ReviewNative(_, _) => {
            !busy
                && selected
                && state.review.is_none()
                && snapshot.is_some_and(|s| s.phase == DeviceMeshPhase::NegotiatedNoNative)
                && name_choice(app, binding).is_ok()
        }
        #[cfg(test)]
        Message::Confirm(_, _) => {
            !busy
                && selected
                && matches!(&state.review, Some(Review::Device(r)) if r.device() == binding.device_id)
        }
        Message::ConfirmNative(_, _) => {
            !busy
                && selected
                && matches!(&state.review, Some(Review::Native(r, requested)) if r.device() == binding.device_id
                    && name_choice(app, binding).is_ok_and(|choice| choice.requested == *requested))
        }
        Message::Refresh(_, _) => !busy && (!selected || state.review.is_none()),
        _ => false,
    }
}

// Cleanup retains the original account/runtime context, but intentionally does not
// require the selected device still to exist or remain unrevoked in a new snapshot.
fn cleanup_scope_current(app: &AppState, account: &str, generation: u64) -> bool {
    matches!(app.screen, super::Screen::Dashboard)
        && app.public_key == account
        && app.feature_generation == generation
        && app
            .device_mesh
            .context
            .as_ref()
            .is_some_and(|(saved, epoch)| saved == account && *epoch == generation)
        && !app.logging_out
        && app.closing_window.is_none()
        && app.feature_retirement.is_none()
        && !app.navigation_open
        && !app.device_mesh.retiring
        && ((app.tab == super::Tab::Overview && app.modal.is_none())
            || matches!(app.modal, Some(super::Modal::DeviceDetails(_))))
}
fn cleanup_current(app: &AppState, message: &Message) -> bool {
    matches!(message, Message::StopOwned { account, generation, sequence }
        if app.device_mesh.controller.is_some() && *sequence == app.device_mesh.sequence
        && cleanup_scope_current(app, account, *generation))
}
pub(super) fn cleanup_available(app: &AppState) -> bool {
    let owned = app.device_mesh.controller.is_some();
    #[cfg(test)]
    let owned = owned
        || matches!(
            app.device_mesh.render_projection,
            Some(RenderProjection::Cleanup)
        );
    owned
        && app
            .device_mesh
            .context
            .as_ref()
            .is_some_and(|(account, generation)| cleanup_scope_current(app, account, *generation))
}
pub(super) fn cleanup_view(app: &AppState) -> Element<'_, AppMessage> {
    let state = &app.device_mesh;
    let Some((account, generation)) = &state.context else {
        return iced::widget::Space::new().height(0).into();
    };
    if !cleanup_available(app) {
        return iced::widget::Space::new().height(0).into();
    }
    let message = Message::StopOwned {
        account: account.clone(),
        generation: *generation,
        sequence: state.sequence,
    };
    let action = Some(AppMessage::DeviceMesh(message));
    let label = if state.cleanup_error.is_some() {
        "Retry disconnecting all devices"
    } else {
        "Disconnect all devices"
    };
    let mut body = column![text("Device connections").size(16)].spacing(8);
    if let Some(error) = &state.cleanup_error {
        body = body.push(text(error).size(13).wrapping(text::Wrapping::WordOrGlyph));
    }
    body.push(management::control(
        app,
        "device-mesh-owned-cleanup",
        label.into(),
        semantics::Metadata::button(),
        action.clone(),
        button(text(label).wrapping(text::Wrapping::WordOrGlyph))
            .padding([8, 12])
            .on_press_maybe(action),
    ))
    .into()
}

#[cfg(test)]
#[path = "device_mesh_app_tests.rs"]
mod tests;
