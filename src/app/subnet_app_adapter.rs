//! Actual original-Provider API adapter. Never opens a session from a UI ID.
use super::super::{
    DeviceDetailsBinding, Message as AppMessage, State as AppState, Subscription, Task, button,
    management, semantics,
};
use super::*;
use centeral::service::{
    DeviceMeshController, DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionCompletion,
    DeviceSubnetConnectionDescription, DeviceSubnetConnectionHandle, DeviceSubnetConnectionPhase,
    DeviceSubnetConnectionReview, DeviceSubnetPacketAddressReview, DeviceSubnetReview,
    DeviceSubnetSetupPhase, DeviceSubnetSetupReview, DeviceSubnetSetupSnapshot, DeviceSubnetStatus,
};
use centeral_sdk::subnet::Ipv4Prefix;
use iced::widget::column;
use std::fmt;

#[path = "subnet_publication_app.rs"]
mod publication;
pub(crate) use publication::FieldTarget as PublicationFieldTarget;
#[cfg(test)]
pub(crate) use publication::{
    RenderProjection as PublicationProjection, set_render_projection as set_publication_projection,
};
#[cfg(test)]
pub(crate) fn is_publication_preview(message: &Message) -> bool {
    publication_preview_action(message).is_some()
}
#[cfg(test)]
pub(crate) fn publication_preview_action(message: &Message) -> Option<&'static str> {
    let Message::Publication(publication::Message::Preview(_, intent)) = message else {
        return None;
    };
    Some(match intent {
        publication::Intent::Edit => "edit",
        publication::Intent::Prefix(..) => "prefix",
        publication::Intent::AddPrefix => "add",
        publication::Intent::RemovePrefix(_) => "remove",
        publication::Intent::Validity(_) => "validity",
        publication::Intent::Review => "review",
        publication::Intent::Withdraw => "withdraw",
        publication::Intent::Confirm => "confirm",
        publication::Intent::Cancel => "cancel",
        publication::Intent::Send(_) => "send",
        publication::Intent::Recover => "recover",
    })
}
pub(crate) fn publication_changes_field(message: &Message) -> bool {
    matches!(
        message,
        Message::Publication(publication::Message::Action(
            _,
            publication::Intent::Prefix(..)
        ))
    )
}
type Result<T> = std::result::Result<T, String>;
#[derive(Clone)]
pub(crate) enum Review {
    Setup(DeviceSubnetSetupReview),
    Addresses(DeviceSubnetPacketAddressReview),
    Grant(DeviceSubnetReview),
    Selection(Selection),
    Connection(DeviceSubnetConnectionReview),
    Decline(DeviceSubnetConnectionReview),
    Recovery,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    context: Context,
    prefix: Ipv4Prefix,
    grant: u64,
    checkpoint: u64,
}
#[derive(Clone)]
pub(crate) struct Catalog {
    setup: DeviceSubnetSetupSnapshot,
    status: Option<DeviceSubnetStatus>,
    incoming: Vec<DeviceSubnetConnectionDescription>,
}
#[derive(Clone)]
pub(crate) enum ConfirmationRecovery {
    NotEntered(Option<String>),
    Original(DeviceSubnetConnectionHandle),
}
#[derive(Default)]
pub(crate) struct Owner {
    publication: Option<publication::State>,
    publication_poll: Option<(PollTicket, Stamp)>,
    model: Option<State<Review>>,
    controller: Option<DeviceMeshController>,
    handle: Option<DeviceSubnetConnectionHandle>,
    recovery_debt: Option<String>,
    recovery_stamp: Option<Stamp>,
    recovery_pending: bool,
    confirmation_recovery: Option<Stamp>,
    selection_hint: Option<Selection>,
    refresh_after_mutation: bool,
    router_label: Option<String>,
    #[cfg(test)]
    render_projection: Option<State<()>>,
}
#[derive(Clone)]
pub(crate) enum Message {
    Publication(publication::Message),
    Open(DeviceDetailsBinding),
    Action(Action),
    Refreshed(PollTicket, Result<Catalog>),
    Reviewed(Stamp, Result<(Review, ReviewText)>),
    Mutated(Stamp, Result<()>, bool),
    Confirmed(Stamp, Result<DeviceSubnetConnectionHandle>),
    Joined(Stamp, Result<DeviceSubnetConnectionCompletion>),
    Recovered(Stamp, Result<()>),
    ConfirmationRecovered(Stamp, Result<ConfirmationRecovery>),
    Tick,
    #[cfg(test)]
    Preview(Action),
}
impl Message {
    /// Retire and exact completions drive Stop/join/recovery. A fresh status Tick
    /// is not needed to drain those entered Tasks, and user intents stay closed.
    // Keep both sides exhaustive: every new variant needs a close-delivery decision.
    #[allow(clippy::match_like_matches_macro)]
    pub(crate) fn is_close_completion(&self) -> bool {
        match self {
            Self::Refreshed(..)
            | Self::Reviewed(..)
            | Self::Mutated(..)
            | Self::Confirmed(..)
            | Self::Joined(..)
            | Self::Recovered(..)
            | Self::ConfirmationRecovered(..)
            | Self::Publication(publication::Message::Finished(..)) => true,
            Self::Publication(publication::Message::Action(..)) => false,
            #[cfg(test)]
            Self::Publication(publication::Message::Preview(..)) => false,
            Self::Open(_) | Self::Action(_) | Self::Tick => false,
            #[cfg(test)]
            Self::Preview(_) => false,
        }
    }
}
#[cfg(test)]
impl Owner {
    /// Start the existing finite original-Provider recovery operation. The owned
    /// test Provider has no saved subnet sessions, so this creates no capability,
    /// registration, connection or native route. Only its Task delivery is delayed.
    pub(crate) fn begin_close_recovery_test(
        &mut self,
        controller: DeviceMeshController,
        account: String,
        provider_generation: u64,
    ) -> (Task<Message>, Message) {
        assert!(is_quiescent(self));
        let mut model = State::new(Context {
            account,
            provider_generation,
            router: "owned-cleanup-test".into(),
        });
        model.availability = Availability::RecoveryRequired("Owned recovery task fixture".into());
        let stamp = model
            .begin_review(&Action::ReviewRecovery(model.stamp()))
            .unwrap();
        model.reviewed(
            &stamp,
            Ok((
                Review::Recovery,
                review_text(
                    ReviewKind::Setup,
                    "Review saved cleanup",
                    Vec::new(),
                    "Clean up",
                ),
            )),
        );
        let (stamp, review) = model.confirm(&stamp).unwrap();
        self.model = Some(model);
        self.controller = Some(controller.clone());
        self.recovery_pending = true;
        self.recovery_stamp = Some(stamp.clone());
        let mut stale = stamp.clone();
        stale.sequence += 1;
        let task = Task::perform(
            async move { (stamp, mutate(controller, review).await, true) },
            |(stamp, result, recovery)| Message::Mutated(stamp, result, recovery),
        );
        (
            task,
            Message::Mutated(
                stale,
                Err("Stale reply must not settle recovery".into()),
                true,
            ),
        )
    }
}
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Publication(_) => "SubnetPublication",
            Self::Open(_) => "SubnetOpen",
            Self::Action(_) => "SubnetAction",
            Self::Refreshed(..) => "SubnetRefreshed",
            Self::Reviewed(..) => "SubnetReviewed",
            Self::Mutated(..) => "SubnetMutated",
            Self::Confirmed(..) => "SubnetConfirmed",
            Self::Joined(..) => "SubnetJoined",
            Self::Recovered(..) => "SubnetRecovered",
            Self::ConfirmationRecovered(..) => "SubnetConfirmationRecovered",
            Self::Tick => "SubnetTick",
            #[cfg(test)]
            Self::Preview(_) => "SubnetPresentationOnly",
        })
    }
}
fn context(binding: &DeviceDetailsBinding) -> Context {
    Context {
        account: binding.account_id.clone(),
        provider_generation: binding.generation,
        router: binding.device_id.clone(),
    }
}
fn visible(app: &AppState, context: &Context) -> bool {
    app.service_runtime.is_some() && visible_detail(app, context)
}
fn visible_detail(app: &AppState, context: &Context) -> bool {
    let Some(current) = super::super::device_inspection::active_binding(app) else {
        return false;
    };
    current.account_id == context.account
        && current.generation == context.provider_generation
        && current.device_id == context.router
        && super::super::device_details_current(app, current)
        && app
            .snapshot
            .devices
            .iter()
            .any(|d| d.id == context.router && !d.current && !d.revoked)
        && !app.navigation_open
        && app.feature_retirement.is_none()
        && !app.logging_out
        && app.closing_window.is_none()
}
fn action_stamp(action: &Action) -> &Stamp {
    match action {
        Action::Refresh(s)
        | Action::ReviewSetup(s)
        | Action::ReviewRecovery(s)
        | Action::ReviewPrefix(s, _)
        | Action::ReviewPermission(s, _)
        | Action::ReviewIncoming(s, _)
        | Action::ReviewIncomingAccess(s, _)
        | Action::Confirm(s)
        | Action::Cancel(s)
        | Action::Stop(s)
        | Action::RetryCleanup(s)
        | Action::DismissOutcome(s) => s,
    }
}
fn action_allowed(app: &AppState, action: &Action) -> bool {
    let Some(model) = &app.subnets.model else {
        return false;
    };
    let stamp = action_stamp(action);
    if matches!(action, Action::Stop(_) | Action::RetryCleanup(_)) {
        return model.stop_allowed(action);
    }
    if matches!(action, Action::DismissOutcome(_)) {
        return model
            .last_outcome
            .as_ref()
            .is_some_and(|last| last.stamp == *stamp)
            && model.confirm_pending.as_ref() != Some(stamp)
            && app.public_key == model.context.account;
    }
    if matches!(action, Action::Confirm(_))
        && app.subnets.publication.as_ref().is_some_and(|p| p.owed())
    {
        return false;
    }
    if app.subnets.recovery_debt.is_some()
        && matches!(
            action,
            Action::ReviewSetup(_)
                | Action::ReviewPrefix(..)
                | Action::ReviewPermission(..)
                | Action::ReviewIncoming(..)
                | Action::ReviewIncomingAccess(..)
        )
    {
        return false;
    }
    !app.subnets.recovery_pending && model.current(stamp) && visible(app, &model.context)
}
fn prefix_text(prefix: Ipv4Prefix) -> String {
    format!("{}/{}", prefix.network(), prefix.length())
}
fn router_label(app: &AppState, context: &Context) -> String {
    let short = if context.router.chars().count() > 20 {
        let first: String = context.router.chars().take(8).collect();
        let last: String = context
            .router
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{first}...{last}")
    } else {
        context.router.clone()
    };
    let mut rows = app
        .snapshot
        .devices
        .iter()
        .filter(|d| d.id == context.router && !d.current && !d.revoked);
    match (rows.next(), rows.next()) {
        (Some(device), None) if !device.name.trim().is_empty() => {
            format!("{} ({short})", device.name.trim())
        }
        _ => short,
    }
}
fn expiry(value: u64) -> String {
    let seconds = value.saturating_sub(super::super::unix_millis()) / 1000;
    format!(
        "{} min {} sec remaining at review",
        seconds / 60,
        seconds % 60
    )
}
async fn catalog(controller: &DeviceMeshController, context: &Context) -> Result<Catalog> {
    let setup = controller.subnet_setup_snapshot().await?;
    if setup
        .account
        .as_ref()
        .is_some_and(|account| account != &context.account)
    {
        return Err("Subnet information belongs to a different account".into());
    }
    let status = if setup.phase == DeviceSubnetSetupPhase::Configured {
        Some(controller.subnet_status().await?)
    } else {
        None
    };
    let incoming = if status.is_some() {
        controller
            .incoming_subnet_connection_requests(&context.router)
            .await?
    } else {
        vec![]
    };
    Ok(Catalog {
        setup,
        status,
        incoming,
    })
}
fn availability(catalog: Catalog, router: &str) -> Availability {
    match catalog.setup.phase {
        DeviceSubnetSetupPhase::NotConfigured => Availability::Unconfigured,
        DeviceSubnetSetupPhase::Unavailable => Availability::Unavailable(
            catalog
                .setup
                .error
                .unwrap_or_else(|| "Subnet setup is unavailable here".into()),
        ),
        DeviceSubnetSetupPhase::RecoveryRequired => Availability::RecoveryRequired(
            catalog
                .setup
                .error
                .unwrap_or_else(|| "Saved subnet operations need cleanup".into()),
        ),
        DeviceSubnetSetupPhase::Configured => {
            let local_publication = catalog
                .status
                .as_ref()
                .and_then(|s| s.publication.as_ref())
                .is_some_and(|p| !p.withdrawn && p.expires_at_ms > super::super::unix_millis());
            let incoming = catalog
                .incoming
                .into_iter()
                .filter_map(|d| {
                    Some(IncomingRequest {
                        session: d.incoming_session?,
                        prefix: prefix_text(d.prefix),
                        expires_at: expiry(d.expires_at_ms),
                    })
                })
                .collect();
            let prefixes = catalog
                .status
                .into_iter()
                .flat_map(|s| s.advertisements)
                .filter(|a| a.router == router && !a.publication.withdrawn)
                .flat_map(|a| {
                    a.publication
                        .prefixes
                        .into_iter()
                        .map(move |prefix| Prefix {
                            canonical: prefix_text(prefix),
                            expires_at: expiry(a.publication.expires_at_ms),
                        })
                })
                .collect();
            // Review/setup availability is not router transit availability.
            Availability::Configured {
                prefixes,
                review_available: true,
                incoming,
                local_publication,
            }
        }
    }
}
fn refresh(owner: &mut Owner) -> Task<Message> {
    let (Some(model), Some(controller)) = (&mut owner.model, owner.controller.clone()) else {
        return Task::none();
    };
    if model.retiring {
        owner.refresh_after_mutation = false;
        return Task::none();
    }
    let Some(ticket) = model.begin_refresh(&model.stamp()) else {
        return Task::none();
    };
    owner.refresh_after_mutation = false;
    owner.publication_poll = owner
        .publication
        .as_ref()
        .map(|p| (ticket.clone(), p.snapshot_stamp()));
    let context = model.context.clone();
    Task::perform(
        async move {
            let result = catalog(&controller, &context).await;
            (ticket, result)
        },
        |(t, r)| Message::Refreshed(t, r),
    )
}
fn review_text(kind: ReviewKind, title: &str, details: Vec<String>, confirm: &str) -> ReviewText {
    ReviewText {
        kind,
        title: title.into(),
        details,
        confirm: confirm.into(),
    }
}
fn connection_review_text(
    label: &str,
    prefix: String,
    expiry: String,
    creates_registration: bool,
) -> ReviewText {
    let mut details = vec![format!("Router: {label}"), format!("Subnet: {prefix}"), expiry,
        "Administrator approval sets up access only to this subnet through the selected device. This does not provide Internet exit access.".into(),
        "Experimental subnet access. Not production-ready.".into()];
    if creates_registration {
        details.push("Register the built-in subnet connection integration.".into());
    }
    review_text(
        ReviewKind::Connection,
        "Review local subnet setup",
        details,
        "Set up local access",
    )
}
fn incoming_review_text(label: &str, d: &DeviceSubnetConnectionDescription) -> ReviewText {
    // The original controller review retains exact session and publication/grant
    // revisions. The product decision concerns requester, prefix and expiry.
    incoming_text(
        label,
        prefix_text(d.prefix),
        expiry(d.expires_at_ms),
        d.creates_packet_registration,
    )
}
fn incoming_text(
    label: &str,
    prefix: String,
    expiry: String,
    creates_registration: bool,
) -> ReviewText {
    let mut details = vec![
        format!("Requesting device: {label}"), format!("Requested subnet: {prefix}"),
        expiry,
        "This computer's current subnet settings include the requested prefix. Linking devices or enabling their device-network connection does not authorize subnet forwarding.".into(),
        "Decline records a local rejection and finishes this session; it does not confirm the other device received the decision. Cancel leaves the request unchanged.".into(),
        "Stopping a decision does not undo a rejection already recorded.".into(),
    ];
    if creates_registration {
        details.push("Adds \"Centeral subnet packets\" to Apps to handle this decision.".into());
    }
    review_text(
        ReviewKind::Decline { applied: false },
        "Review incoming subnet request",
        details,
        "Decline request",
    )
}
fn incoming_access_text(label: &str, d: &DeviceSubnetConnectionDescription) -> ReviewText {
    incoming_access_details(
        label,
        prefix_text(d.prefix),
        expiry(d.expires_at_ms),
        &d.remote_device,
        d.creates_packet_registration,
    )
}
fn incoming_access_details(
    label: &str,
    prefix: String,
    expiry: String,
    remote_device: &str,
    creates_registration: bool,
) -> ReviewText {
    let mut details = vec![
        format!("Linked device: {label}"),
        format!("Requested subnet: {prefix}; {expiry}"),
        "Experimental subnet access. Not production-ready.".into(),
        "Accept requests administrator approval for temporary network, routing and firewall changes limited to this subnet. No Internet exit access.".into(),
        "Up to 1,024 connections are tracked per session, including ended connections. When full, existing connections can continue but new ones cannot start.".into(),
        "To continue, Stop, wait for cleanup, then review a new request. Stop interrupts current connections; there is no automatic restart.".into(),
        "Cancel leaves this request unchanged.".into(),
        format!("Device ID: {remote_device}"),
    ];
    if creates_registration {
        details.push("Adds \"Centeral subnet packets\" to Apps for this connection.".into());
    }
    review_text(
        ReviewKind::Connection,
        "Allow this device to use a subnet",
        details,
        "Accept request",
    )
}
async fn confirm_review(
    controller: DeviceMeshController,
    review: DeviceSubnetConnectionReview,
    decline: bool,
) -> Result<DeviceSubnetConnectionHandle> {
    if !decline {
        return controller.confirm_subnet_connection(review).await;
    }
    let outcome = controller.decline_subnet_connection(review.clone()).await?;
    let original = review
        .original_operation()
        .ok_or("Original decline owner is unavailable")?;
    let complete = final_completion(&original.operation(), outcome)?;
    if let Some(error) = complete.operation_error {
        return Err(error);
    }
    Ok(original)
}
async fn prepare_review(
    controller: DeviceMeshController,
    context: Context,
    action: Action,
    selection_hint: Option<Selection>,
    label: String,
) -> Result<(Review, ReviewText)> {
    match action {
        Action::ReviewIncoming(_, ref session) | Action::ReviewIncomingAccess(_, ref session) => {
            let accept = matches!(action, Action::ReviewIncomingAccess(..));
            let review = controller.review_incoming_subnet_connection(&context.router, session.as_str()).await?;
            let d = review.description();
            if d.account != context.account || d.remote_device != context.router || d.consumer
                || d.incoming_session.as_deref() != Some(session.as_str()) {
                return Err("Reviewed incoming subnet identity differs".into());
            }
            let text = if accept { incoming_access_text(&label, d) } else { incoming_review_text(&label, d) };
            Ok((if accept { Review::Connection(review) } else { Review::Decline(review) }, text))
        }
        Action::ReviewPermission(_, value) => {
            let prefix: Ipv4Prefix = value.parse().map_err(|_| "Selected prefix is not canonical")?;
            permission_review(&controller, &context.router, prefix, &label).await
        }
        Action::ReviewSetup(_) => {
            let review = controller.review_subnet_setup(&context.router).await?;
            if review.device()? != context.router { return Err("Reviewed router changed".into()); }
            let mut details = vec![format!("Router: {label}"), "This enables saved subnet permissions only. No connection or route starts.".into()];
            if review.initializes_mesh_store()? { details.push("Create local device-network settings.".into()); }
            if review.creates_registration()? { details.push("Register the built-in subnet policy integration.".into()); }
            Ok((Review::Setup(review), review_text(ReviewKind::Setup, "Set up subnet permissions", details, "Save setup")))
        }
        Action::ReviewRecovery(_) => Ok((Review::Recovery, review_text(ReviewKind::Setup, "Clean up saved subnet operations", vec![
            "Stop and reconcile all saved subnet operations on this device, including other router selections.".into(),
            "This does not reconnect, change saved permissions, or stop ordinary device connections.".into(),
        ], "Clean up saved operations"))),
        Action::ReviewPrefix(_, value) => {
            let prefix: Ipv4Prefix = value.parse().map_err(|_| "Selected prefix is not canonical")?;
            let addresses = controller.review_subnet_packet_addresses(&context.router).await?;
            if addresses.addresses().changed {
                let text = review_text(ReviewKind::Setup, "Assign device-network addresses", vec![
                    format!("This device: {}", addresses.addresses().local), format!("Router device: {}", addresses.addresses().peer),
                    "Save these addresses before selecting a subnet. Existing active connections are not stopped.".into(),
                ], "Save addresses");
                return Ok((Review::Addresses(addresses), text));
            }
            let status = controller.subnet_status().await?;
            let grant = status.grants.iter().filter(|g| g.router == context.router && g.prefix == prefix && !g.revoked && g.expires_at_ms > super::super::unix_millis()).max_by_key(|g| g.revision);
            let Some(grant) = grant else {
                return permission_review(&controller, &context.router, prefix, &label).await;
            };
            // selected is aggregate across routers. Only our actual successful
            // select receipt advances this UI; connection review still rechecks.
            let selection = Selection { context: context.clone(), prefix, grant: grant.revision, checkpoint: status.checkpoint_revision };
            if selection_hint.as_ref() != Some(&selection) {
                return Ok((Review::Selection(selection),
                    review_text(ReviewKind::Setup, "Select this subnet", vec![
                        format!("Router: {label}"), format!("Subnet: {}", prefix_text(prefix)),
                        "Replace this router's current subnet selection with this prefix. Other routers are unchanged.".into(),
                        "Selection alone does not start a route or connection.".into(),
                    ], "Select subnet")));
            }
            let review = controller.review_subnet_connection(&context.router, grant.revision).await?;
            let d = review.description();
            if d.account != context.account || d.remote_device != context.router || !d.consumer { return Err("Reviewed subnet identity differs".into()); }
            let text = connection_review_text(&label, prefix_text(d.prefix), expiry(d.expires_at_ms), d.creates_packet_registration);
            Ok((Review::Connection(review), text))
        }
        _ => Err("Subnet review action changed".into()),
    }
}
async fn permission_review(
    controller: &DeviceMeshController,
    router: &str,
    prefix: Ipv4Prefix,
    label: &str,
) -> Result<(Review, ReviewText)> {
    let review = controller.review_subnet_prefix(router, prefix).await?;
    if review.device()? != router {
        return Err("Reviewed router changed".into());
    }
    let text = review_text(
        ReviewKind::Setup,
        "Approve this subnet",
        vec![
            format!("Router: {label}"),
            format!("Subnet: {}", prefix_text(review.prefix()?)),
            format!("Permission expires {}", expiry(review.expires_at_ms()?)),
            "Save permission for this exact prefix. No connection or route starts.".into(),
        ],
        "Approve subnet",
    );
    Ok((Review::Grant(review), text))
}
async fn mutate(controller: DeviceMeshController, review: Review) -> Result<()> {
    match review {
        Review::Setup(review) => controller.enable_subnet_setup(review).await.map(|_| ()),
        Review::Addresses(review) => controller
            .initialize_subnet_packet_addresses(review)
            .await
            .map(|_| ()),
        Review::Grant(review) => controller.approve_subnet_prefix(review).await.map(|_| ()),
        Review::Selection(Selection {
            context,
            prefix,
            grant,
            checkpoint,
        }) => {
            let current = controller.subnet_status().await?;
            if current.checkpoint_revision != checkpoint
                || !current.grants.iter().any(|g| {
                    g.router == context.router
                        && g.revision == grant
                        && g.prefix == prefix
                        && !g.revoked
                })
            {
                return Err("Subnet selection changed; review it again".into());
            }
            let selected = controller
                .select_subnet_grants(&context.router, &[grant], checkpoint)
                .await?;
            if selected.checkpoint_revision != checkpoint || !selected.selected.contains(&prefix) {
                return Err("Selected subnet receipt changed; review it again".into());
            }
            Ok(())
        }
        Review::Recovery => {
            let handles = controller.recover_subnet_connections().await?;
            let mut errors = Vec::new();
            for handle in handles {
                match handle.join().await {
                    Ok(outcome) if outcome.whole_joined && outcome.cleanup_error.is_none() => {}
                    Ok(outcome) => errors.push(
                        outcome
                            .cleanup_error
                            .unwrap_or_else(|| "Saved subnet cleanup is still pending".into()),
                    ),
                    Err(error) => errors.push(error),
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
        Review::Connection(_) | Review::Decline(_) => {
            Err("Connection confirmation requires its original owner".into())
        }
    }
}
fn stop(owner: &mut Owner) -> Task<Message> {
    let Some(model) = &mut owner.model else {
        return Task::none();
    };
    let Some(stamp) = model.request_stop() else {
        return Task::none();
    };
    let Some(Review::Connection(review) | Review::Decline(review)) = model.original_review(&stamp)
    else {
        return Task::none();
    };
    review.request_stop();
    if owner.handle.is_none() {
        owner.handle = review.original_operation();
    }
    let Some(handle) = owner.handle.clone() else {
        // None is not proof that no durable intent was entered. Wait for the
        // exact confirmation delivery, then retain uncertainty if still absent.
        if model.confirm_pending.is_none() && owner.confirmation_recovery.is_none() {
            let Some(controller) = owner.controller.clone() else {
                return Task::none();
            };
            let review = review.clone();
            owner.confirmation_recovery = Some(stamp.clone());
            return Task::perform(
                async move {
                    let result =
                        controller
                            .recover_subnet_confirmation(&review)
                            .await
                            .map(|value| match value {
                                DeviceSubnetConfirmationRecovery::NotEntered {
                                    confirmation_error,
                                } => ConfirmationRecovery::NotEntered(confirmation_error),
                                DeviceSubnetConfirmationRecovery::Original(handle) => {
                                    ConfirmationRecovery::Original(handle)
                                }
                            });
                    (stamp, result)
                },
                |(s, r)| Message::ConfirmationRecovered(s, r),
            );
        }
        return Task::none();
    };
    handle.request_stop();
    if !model.begin_join(&stamp) {
        return Task::none();
    }
    Task::perform(async move { (stamp, handle.join().await) }, |(s, r)| {
        Message::Joined(s, r)
    })
}
fn phase(value: DeviceSubnetConnectionPhase) -> Phase {
    match value {
        DeviceSubnetConnectionPhase::WaitingSession => Phase::WaitingPeer,
        DeviceSubnetConnectionPhase::Negotiating => Phase::Negotiating,
        DeviceSubnetConnectionPhase::NegotiatedNoNative => Phase::NegotiatedNoNative,
        DeviceSubnetConnectionPhase::PreparingNative => Phase::Prepared,
        DeviceSubnetConnectionPhase::AwaitingConsent => Phase::AwaitingConsent,
        DeviceSubnetConnectionPhase::EnabledReceipt => Phase::EnabledReceipt,
        DeviceSubnetConnectionPhase::Stopping => Phase::Stopping,
        DeviceSubnetConnectionPhase::CleanupPending => Phase::CleanupPending,
        DeviceSubnetConnectionPhase::Closed => Phase::NativeClosed,
    }
}
fn tick(owner: &mut Owner) -> Task<Message> {
    let (Some(model), Some(handle)) = (&mut owner.model, &owner.handle) else {
        return Task::none();
    };
    let Some(stamp) = model.operation.as_ref().map(|o| o.stamp.clone()) else {
        return Task::none();
    };
    match handle.snapshot() {
        Ok(snapshot) if snapshot.operation == handle.operation() => {
            let ending = snapshot.whole_joined
                || matches!(
                    snapshot.phase,
                    DeviceSubnetConnectionPhase::Closed
                        | DeviceSubnetConnectionPhase::Stopping
                        | DeviceSubnetConnectionPhase::CleanupPending
                );
            let router_notice = {
                #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                {
                    snapshot
                        .native
                        .as_ref()
                        .and_then(|native| native.router_notice.clone())
                }
                #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
                {
                    None
                }
            };
            model.observe(
                &stamp,
                Observation {
                    router_notice,
                    phase: phase(snapshot.phase),
                    operation_error: snapshot.operation_error,
                    cleanup_error: snapshot.cleanup_error,
                },
            );
            if ending
                && !model
                    .operation
                    .as_ref()
                    .is_some_and(|o| o.observation.cleanup_error.is_some())
            {
                return stop(owner);
            }
        }
        Ok(_) => model.error = Some("Original subnet operation identity changed".into()),
        Err(error) => model.error = Some(error),
    }
    Task::none()
}
pub(crate) fn update(app: &mut AppState, message: Message) -> Task<Message> {
    #[cfg(test)]
    if matches!(message, Message::Preview(_)) {
        return Task::none();
    }
    match &message {
        Message::Open(b) if !visible(app, &context(b)) => return Task::none(),
        Message::Action(a) if !action_allowed(app, a) => return Task::none(),
        Message::Publication(message @ publication::Message::Action(..))
            if !publication::allowed(app, message) =>
        {
            return Task::none();
        }
        _ => {}
    }
    if let Message::Open(b) = &message {
        let next = context(b);
        let label = router_label(app, &next);
        if app
            .subnets
            .model
            .as_ref()
            .is_some_and(|m| m.context != next)
            && !is_quiescent(&app.subnets)
        {
            return Task::none();
        }
        if app.subnets.model.as_ref().is_none_or(|m| m.context != next) {
            let Some(runtime) = &app.service_runtime else {
                return Task::none();
            };
            let previous_result = app
                .subnets
                .model
                .as_mut()
                .and_then(|m| m.last_outcome.take())
                .filter(|last| last.stamp.context.account == next.account);
            app.subnets.publication = Some(publication::State::new(next.clone(), label.clone()));
            let mut model = State::new(next);
            model.last_outcome = previous_result;
            app.subnets.model = Some(model);
            app.subnets.controller = Some(runtime.device_mesh_controller());
            app.subnets.selection_hint = None;
            app.subnets.router_label = Some(label);
        }
    }
    let current_label = app
        .subnets
        .model
        .as_ref()
        .map(|model| router_label(app, &model.context));
    let owner = &mut app.subnets;
    match message {
        Message::Publication(message) => publication::update(owner, message),
        Message::Open(_) => refresh(owner),
        Message::Action(Action::Refresh(_)) => refresh(owner),
        Message::Action(
            action @ (Action::ReviewSetup(_)
            | Action::ReviewPrefix(..)
            | Action::ReviewPermission(..)
            | Action::ReviewIncoming(..)
            | Action::ReviewIncomingAccess(..)
            | Action::ReviewRecovery(_)),
        ) => {
            let (Some(model), Some(controller)) = (&mut owner.model, owner.controller.clone())
            else {
                return Task::none();
            };
            let Some(stamp) = model.begin_review(&action) else {
                return Task::none();
            };
            let context = model.context.clone();
            let hint = owner.selection_hint.clone();
            let label = current_label.unwrap_or_else(|| context.router.clone());
            owner.router_label = Some(label.clone());
            Task::perform(
                async move {
                    (
                        stamp,
                        prepare_review(controller, context, action, hint, label).await,
                    )
                },
                |(s, r)| Message::Reviewed(s, r),
            )
        }
        Message::Action(Action::Cancel(stamp)) => {
            if let Some(model) = &mut owner.model {
                model.cancel_review(&stamp);
            }
            Task::none()
        }
        Message::Action(Action::DismissOutcome(stamp)) => {
            if let Some(model) = &mut owner.model {
                model.dismiss_outcome(&stamp);
            }
            Task::none()
        }
        Message::Action(Action::Confirm(stamp)) => {
            let (Some(model), Some(controller)) = (&mut owner.model, owner.controller.clone())
            else {
                return Task::none();
            };
            let Some((stamp, review)) = model.confirm(&stamp) else {
                return Task::none();
            };
            let decline = matches!(review, Review::Decline(_));
            if let Review::Connection(review) | Review::Decline(review) = review {
                Task::perform(
                    async move { (stamp, confirm_review(controller, review, decline).await) },
                    |(s, r)| Message::Confirmed(s, r),
                )
            } else {
                let recovery = matches!(review, Review::Recovery);
                if recovery {
                    owner.recovery_stamp = Some(stamp.clone());
                    owner.recovery_pending = true;
                }
                Task::perform(
                    async move { (stamp, mutate(controller, review).await, recovery) },
                    |(s, r, c)| Message::Mutated(s, r, c),
                )
            }
        }
        Message::Action(Action::Stop(_) | Action::RetryCleanup(_)) => stop(owner),
        Message::Refreshed(ticket, result) => {
            if owner.model.as_ref().is_some_and(|model| {
                model.pending_poll.as_ref() == Some(&ticket)
                    && model.current(&ticket.stamp)
                    && !model.retiring
            }) && let (Some(publication), Ok(catalog)) = (&mut owner.publication, &result)
                && let Some((_, stamp)) = owner
                    .publication_poll
                    .take()
                    .filter(|(poll, _)| poll == &ticket)
            {
                publication.observe(&stamp, catalog.status.as_ref());
            }
            if let Some(model) = &mut owner.model {
                let router = model.context.router.clone();
                let debt = owner.recovery_debt.clone();
                model.refreshed(
                    ticket,
                    result.map(|c| {
                        debt.map_or_else(
                            || availability(c, &router),
                            Availability::RecoveryRequired,
                        )
                    }),
                );
            }
            if owner.model.as_ref().is_some_and(|m| m.retiring) {
                stop(owner)
            } else if owner.refresh_after_mutation {
                refresh(owner)
            } else {
                Task::none()
            }
        }
        Message::Reviewed(stamp, result) => {
            if let Some(model) = &mut owner.model {
                if model.review_pending.as_ref() == Some(&stamp) && result.is_err() {
                    owner.selection_hint = None;
                }
                model.reviewed(&stamp, result);
            }
            if owner.model.as_ref().is_some_and(|m| m.retiring) {
                stop(owner)
            } else {
                Task::none()
            }
        }
        Message::Mutated(stamp, result, recovery) => {
            if let Some(model) = &mut owner.model {
                if model.confirm_pending.as_ref() != Some(&stamp) {
                    return Task::none();
                }
                owner.selection_hint = if result.is_ok() {
                    match model.original_review(&stamp) {
                        Some(Review::Selection(selection)) => Some(selection.clone()),
                        _ => None,
                    }
                } else {
                    None
                };
                if recovery {
                    owner.recovery_pending = false;
                    owner.recovery_debt = result.as_ref().err().cloned();
                }
                model.setup_completed(&stamp, result);
            }
            owner.refresh_after_mutation = true;
            refresh(owner)
        }
        Message::Recovered(stamp, result) => {
            if owner.recovery_stamp.as_ref() != Some(&stamp) || !owner.recovery_pending {
                return Task::none();
            }
            owner.recovery_pending = false;
            owner.recovery_debt = result.err();
            owner.refresh_after_mutation = true;
            refresh(owner)
        }
        Message::ConfirmationRecovered(stamp, result) => {
            if owner.confirmation_recovery.as_ref() != Some(&stamp) {
                return Task::none();
            }
            owner.confirmation_recovery = None;
            let Some(model) = &mut owner.model else {
                return Task::none();
            };
            match result {
                Ok(ConfirmationRecovery::NotEntered(operation_error)) => {
                    model.not_entered(&stamp, Completion { operation_error });
                    Task::none()
                }
                Ok(ConfirmationRecovery::Original(handle)) => {
                    let expected = match model.original_review(&stamp) {
                        Some(Review::Connection(review) | Review::Decline(review)) => {
                            review.original_operation()
                        }
                        _ => None,
                    };
                    if !expected.is_some_and(|original| original.operation() == handle.operation())
                    {
                        model.observe(
                            &stamp,
                            Observation {
                                router_notice: None,
                                phase: Phase::CleanupPending,
                                operation_error: None,
                                cleanup_error: Some(
                                    "Recovered subnet operation does not match the original review"
                                        .into(),
                                ),
                            },
                        );
                        return Task::none();
                    }
                    owner.handle = Some(handle);
                    stop(owner)
                }
                Err(error) => {
                    model.observe(
                        &stamp,
                        Observation {
                            router_notice: None,
                            phase: Phase::CleanupPending,
                            operation_error: None,
                            cleanup_error: Some(error),
                        },
                    );
                    Task::none()
                }
            }
        }
        Message::Confirmed(stamp, result) => {
            let Some(model) = &mut owner.model else {
                return Task::none();
            };
            if model.confirm_pending.as_ref() != Some(&stamp) {
                return Task::none();
            }
            let original = match model.original_review(&stamp) {
                Some(Review::Connection(review) | Review::Decline(review)) => {
                    review.original_operation()
                }
                _ => None,
            };
            let delivered = result.as_ref().map(|_| ()).map_err(Clone::clone);
            model.confirmation_returned(&stamp, delivered);
            // Stop may already have joined the original service owner while
            // this Task delivery was pending. Drain; never recreate it.
            if model.operation.is_none() {
                return Task::none();
            }
            match (result, original) {
                (Ok(handle), Some(original)) if handle.operation() == original.operation() => {
                    owner.handle = Some(original)
                }
                (Err(_), Some(original)) => owner.handle = Some(original),
                _ => {
                    model.error = Some("Original subnet confirmation is unresolved; cleanup ownership is retained.".into());
                    return stop(owner);
                }
            }
            if model.retiring
                || model
                    .operation
                    .as_ref()
                    .is_some_and(|o| o.stop_requested || o.observation.operation_error.is_some())
            {
                stop(owner)
            } else {
                tick(owner)
            }
        }
        Message::Joined(stamp, result) => {
            let Some(model) = &mut owner.model else {
                return Task::none();
            };
            if !model
                .operation
                .as_ref()
                .is_some_and(|o| o.stamp == stamp && o.join_pending)
            {
                return Task::none();
            }
            let result = result.and_then(|outcome| {
                let expected = owner
                    .handle
                    .as_ref()
                    .ok_or("Original subnet handle is absent")?
                    .operation();
                final_completion(&expected, outcome)
            });
            let complete = result.is_ok();
            model.joined(&stamp, result);
            if complete {
                owner.handle = None;
                owner.selection_hint = None;
            }
            if complete
                && model
                    .last_outcome
                    .as_ref()
                    .is_some_and(|last| matches!(last.kind, ReviewKind::Decline { .. }))
            {
                owner.refresh_after_mutation = true;
                refresh(owner)
            } else {
                Task::none()
            }
        }
        Message::Tick => tick(owner),
        #[cfg(test)]
        Message::Preview(_) => Task::none(),
    }
}
fn final_completion(
    expected: &centeral_sdk::protocol::SessionOperationId,
    outcome: DeviceSubnetConnectionCompletion,
) -> Result<Completion> {
    if &outcome.operation != expected {
        return Err("Subnet completion belongs to another operation".into());
    }
    if !outcome.whole_joined || outcome.cleanup_error.is_some() {
        return Err(outcome
            .cleanup_error
            .unwrap_or_else(|| "Original subnet cleanup has not finished".into()));
    }
    Ok(Completion {
        operation_error: outcome.operation_error,
    })
}
pub(crate) fn is_quiescent(owner: &Owner) -> bool {
    owner
        .publication
        .as_ref()
        .is_none_or(publication::State::quiescent)
        && owner.handle.is_none()
        && owner.confirmation_recovery.is_none()
        && owner.recovery_debt.is_none()
        && !owner.recovery_pending
        && owner.model.as_ref().is_none_or(State::quiescent)
}
pub(crate) fn cleanup_error(owner: &Owner) -> Option<&str> {
    owner
        .publication
        .as_ref()
        .and_then(publication::State::cleanup_error)
        .or(owner.recovery_debt.as_deref())
        .or_else(|| {
            owner
                .model
                .as_ref()?
                .operation
                .as_ref()?
                .observation
                .cleanup_error
                .as_deref()
        })
}
pub(crate) fn retire(owner: &mut Owner) -> Task<Message> {
    if let Some(publication) = &mut owner.publication {
        publication.retire();
    }
    if let Some(model) = &mut owner.model {
        model.retire();
    }
    stop(owner)
}
pub(crate) fn retry_cleanup(owner: &mut Owner) -> Task<Message> {
    let publication = publication::retry(owner);
    Task::batch([publication, retry_connection_cleanup(owner)])
}
fn retry_connection_cleanup(owner: &mut Owner) -> Task<Message> {
    if owner.recovery_debt.is_some()
        && !owner.recovery_pending
        && let (Some(stamp), Some(controller)) =
            (owner.recovery_stamp.clone(), owner.controller.clone())
    {
        owner.recovery_pending = true;
        return Task::perform(
            async move { (stamp, mutate(controller, Review::Recovery).await) },
            |(s, r)| Message::Recovered(s, r),
        );
    }
    stop(owner)
}
pub(crate) fn provider_started(owner: &mut Owner) {
    if is_quiescent(owner) {
        *owner = Owner::default();
    }
}
pub(crate) fn subscription(owner: &Owner) -> Subscription<Message> {
    if owner.handle.is_some() {
        iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    }
}
#[derive(Clone, Debug)]
pub(crate) struct SemanticTarget(Message);
pub(crate) fn semantic_target(message: &Message) -> Option<SemanticTarget> {
    #[cfg(test)]
    if matches!(message, Message::Preview(_)) {
        return Some(SemanticTarget(message.clone()));
    }
    #[cfg(test)]
    if is_publication_preview(message) {
        return Some(SemanticTarget(message.clone()));
    }
    matches!(
        message,
        Message::Open(_)
            | Message::Action(_)
            | Message::Publication(publication::Message::Action(..))
    )
    .then(|| SemanticTarget(message.clone()))
}
pub(crate) fn resolve_semantic(app: &AppState, target: SemanticTarget) -> Option<Message> {
    #[cfg(test)]
    if let Message::Preview(action) = &target.0 {
        return app
            .subnets
            .render_projection
            .as_ref()
            .filter(|model| {
                model.current(action_stamp(action)) && visible_detail(app, &model.context)
            })
            .map(|_| target.0);
    }
    match &target.0 {
        Message::Open(b) if visible(app, &context(b)) => Some(target.0),
        Message::Action(action) if action_allowed(app, action) => Some(target.0),
        Message::Publication(message) if publication::allowed(app, message) => Some(target.0),
        _ => None,
    }
}
fn control<'a>(
    app: &'a AppState,
    id: String,
    label: String,
    action: Option<Action>,
) -> Element<'a, AppMessage> {
    let action = action
        .filter(|a| action_allowed(app, a))
        .map(|a| AppMessage::Subnets(Message::Action(a)));
    management::control(
        app,
        id,
        label.clone(),
        semantics::Metadata::button(),
        action.clone(),
        button(text(label).wrapping(text::Wrapping::WordOrGlyph))
            .padding([8, 12])
            .on_press_maybe(action),
    )
}
fn subnet_setup_hint(app: &AppState) -> &'static str {
    use super::super::{FeatureRetirement, Screen, runtime_retry_button_action};

    if app.logging_out || app.feature_retirement == Some(FeatureRetirement::ExitAccount) {
        "Subnet setup is paused while you sign out."
    } else if app.closing_window.is_some() {
        "Subnet setup is paused while Centeral closes."
    } else if !app.runtime_stops.is_empty() || app.feature_retirement.is_some() {
        "Subnet setup is paused during local service cleanup."
    } else if app.service_runtime.is_some() {
        "Review this device's advertised subnets and local setup."
    } else if app.swarm_starting {
        "Centeral is starting. You can wait here."
    } else if app.service_starting {
        "The local service is starting. You can wait here."
    } else if matches!(app.screen, Screen::Dashboard) && runtime_retry_button_action(app).is_some()
    {
        if super::super::device_inspection::blocks_background(app) {
            "The local service is offline. Close details to use Retry now."
        } else {
            "The local service is offline. Use Retry now on this page."
        }
    } else {
        "The local service is offline. Subnet setup is unavailable."
    }
}

pub(crate) fn view_panel<'a>(
    app: &'a AppState,
    b: &DeviceDetailsBinding,
) -> Element<'a, AppMessage> {
    #[cfg(test)]
    if let Some(model) = app
        .subnets
        .render_projection
        .as_ref()
        .filter(|model| model.context == context(b))
    {
        return column![
            super::view(model, |id, label, action| {
                let action = action.map(|action| AppMessage::Subnets(Message::Preview(action)));
                management::control(
                    app,
                    id,
                    label.clone(),
                    semantics::Metadata::button(),
                    action.clone(),
                    button(text(label).wrapping(text::Wrapping::WordOrGlyph))
                        .padding([8, 12])
                        .on_press_maybe(action),
                )
            }),
            publication::view(app)
        ]
        .spacing(8)
        .into();
    }
    if let Some(model) = &app.subnets.model {
        if model.context == context(b) {
            return column![text(if app.service_runtime.is_none() { "The local service is unavailable. Setup is disabled; existing cleanup controls remain available." } else { "Experimental subnet access requires explicit permission and setup. Not production-ready." }).size(13).wrapping(text::Wrapping::WordOrGlyph),
                super::view(model, |id,label,action| control(app,id,label,action)), publication::view(app)].spacing(8).into();
        }
        if !is_quiescent(&app.subnets) {
            return column![
                text("Finish the original subnet operation before choosing another router.")
                    .wrapping(text::Wrapping::WordOrGlyph),
                cleanup_view(app)
            ]
            .spacing(8)
            .into();
        }
    }
    let action = visible(app, &context(b)).then(|| AppMessage::Subnets(Message::Open(b.clone())));
    let check = management::control(
        app,
        format!(
            "subnet-open:{}:{}:{}",
            b.account_id, b.generation, b.device_id
        ),
        "Check subnet setup".into(),
        semantics::Metadata::button(),
        action.clone(),
        button(text("Check subnet setup"))
            .style(super::super::subtle_button_style)
            .on_press_maybe(action),
    );
    column![
        iced::widget::row![text("Subnet access").size(16), check]
            .spacing(12)
            .align_y(iced::alignment::Vertical::Center)
            .wrap(),
        text(subnet_setup_hint(app))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
    ]
    .spacing(8)
    .into()
}
pub(crate) fn cleanup_available(app: &AppState) -> bool {
    app.subnets.model.as_ref().is_some_and(|m| {
        (m.operation.is_some()
            || app.subnets.recovery_debt.is_some()
            || app
                .subnets
                .publication
                .as_ref()
                .is_some_and(publication::State::owed))
            && m.context.account == app.public_key
    })
}
pub(crate) fn cleanup_view(app: &AppState) -> Element<'_, AppMessage> {
    let Some(model) = &app.subnets.model else {
        return iced::widget::Space::new().into();
    };
    if !cleanup_available(app) {
        return iced::widget::Space::new().into();
    }
    column![
        text(format!(
            "Subnet operation: {}",
            app.subnets
                .router_label
                .as_deref()
                .unwrap_or(&model.context.router)
        ))
        .size(14)
        .wrapping(text::Wrapping::WordOrGlyph),
        text(format!("Device ID: {}", model.context.router))
            .size(12)
            .wrapping(text::Wrapping::WordOrGlyph),
        super::view(model, |id, label, action| control(app, id, label, action)),
        publication::view(app)
    ]
    .spacing(8)
    .into()
}

/// Presentation-only states for the existing renderer harness. Unit is not a
/// service review; Preview messages cannot dispatch any mutation or owner API.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum RenderProjection {
    Loading,
    Unavailable,
    Prefix,
    Review,
    IncomingRequests,
    IncomingReview,
    IncomingAccessReview,
    Declining,
    Declined,
    NativeUnsupported,
    RouterCapacityFull,
    RouterObservationUnavailable,
    Stopping,
    Cleanup,
    FinalError,
}
#[cfg(test)]
pub(crate) fn set_render_projection(
    app: &mut AppState,
    binding: &DeviceDetailsBinding,
    projection: RenderProjection,
) {
    let mut model = State::<()>::new(context(binding));
    let stamp = model.stamp();
    model.availability = Availability::Configured {
        prefixes: vec![Prefix {
            canonical: "192.168.30.0/24".into(),
            expires_at: "12 min 30 sec remaining at review".into(),
        }],
        review_available: true,
        incoming: vec![],
        local_publication: false,
    };
    match projection {
        RenderProjection::Loading => model.availability = Availability::Loading,
        RenderProjection::Unavailable => model.availability = Availability::Unavailable("Subnet setup is unavailable on this device. Check the local service status.".into()),
        RenderProjection::Prefix => {},
        RenderProjection::Review => model.review = Some(super::Review { capability: (), text: connection_review_text(
            "Studio desktop (bbbbbbbb...bbbbbbbb)", "192.168.30.0/24".into(), "Permission expires in 12 min 30 sec.".into(), true) }),
        RenderProjection::IncomingRequests => model.availability = Availability::Configured {
            prefixes: vec![], review_available: true, local_publication: true,
            incoming: vec![IncomingRequest { session: "request-1".into(), prefix: "192.168.30.0/24".into(), expires_at: "12 min remaining at review".into() }],
        },
        RenderProjection::IncomingReview => model.review = Some(super::Review { capability: (), text: incoming_text(
            "Studio desktop (bbbbbbbb...bbbbbbbb)", "192.168.30.0/24".into(), "12 min remaining at review".into(), true) }),
        RenderProjection::IncomingAccessReview => model.review = Some(super::Review { capability: (), text: incoming_access_details(
            "Studio desktop (bbbbbbbb...bbbbbbbb)", "192.168.30.0/24".into(),
            expiry(super::super::unix_millis() + 720_000), &model.context.router, true) }),
        RenderProjection::Declining => model.operation = Some(super::Operation {
            stamp, kind: ReviewKind::Decline { applied: false }, original_review: (), stop_requested: false, join_pending: false,
            observation: Observation { router_notice: None, phase: Phase::Preparing, operation_error: None, cleanup_error: None },
        }),
        RenderProjection::Declined => model.last_outcome = Some(super::LastOutcome {
            stamp, kind: ReviewKind::Decline { applied: true }, operation_error: None,
        }),
        RenderProjection::NativeUnsupported => model.operation = Some(super::Operation {
            stamp, kind: ReviewKind::Connection, original_review: (), stop_requested: false, join_pending: false,
            observation: Observation { router_notice: None, phase: Phase::NegotiatedNoNative, operation_error: None, cleanup_error: None },
        }),
        RenderProjection::RouterCapacityFull | RenderProjection::RouterObservationUnavailable => model.operation = Some(super::Operation {
            stamp: stamp.clone(), kind: ReviewKind::Connection, original_review: (),
            observation: Observation {
                phase: Phase::EnabledReceipt,
                router_notice: Some(if matches!(projection, RenderProjection::RouterCapacityFull) {
                    "This subnet session cannot start new connections because its capacity is full. Existing connections remain available."
                } else {
                    "Subnet connection capacity could not be checked. Availability for new connections is unknown."
                }.into()),
                operation_error: None, cleanup_error: None,
            },
            stop_requested: false, join_pending: false,
        }),
        RenderProjection::Stopping | RenderProjection::Cleanup => model.operation = Some(super::Operation {
            stamp: stamp.clone(), kind: ReviewKind::Connection, original_review: (),
            observation: Observation { router_notice: None, phase: if matches!(projection, RenderProjection::Cleanup) { Phase::CleanupPending } else { Phase::Stopping },
                operation_error: Some("System authorization did not finish.".into()),
                cleanup_error: matches!(projection, RenderProjection::Cleanup).then(|| "The selected route still needs cleanup. Retry the original cleanup before starting another connection.".into()) },
            stop_requested: true, join_pending: false,
        }),
        RenderProjection::FinalError => model.last_outcome = Some(super::LastOutcome { kind: ReviewKind::Connection,
            stamp, operation_error: Some("The router did not finish negotiation".into()),
        }),
    }
    app.subnets.render_projection = Some(model);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn operation(sequence: u64) -> centeral_sdk::protocol::SessionOperationId {
        centeral_sdk::protocol::SessionOperationId {
            namespace: "a".repeat(32),
            sequence,
        }
    }
    #[test]
    fn actual_completion_preserves_unpolled_failure_but_rejects_wrong_or_unjoined_owner() {
        let expected = operation(1);
        let outcome = |operation, whole_joined, cleanup_error| DeviceSubnetConnectionCompletion {
            operation,
            operation_error: Some("authorization rejected".into()),
            cleanup_error,
            whole_joined,
        };
        let final_value =
            final_completion(&expected, outcome(expected.clone(), true, None)).unwrap();
        assert_eq!(
            final_value.operation_error.as_deref(),
            Some("authorization rejected")
        );
        assert!(final_completion(&expected, outcome(operation(2), true, None)).is_err());
        assert!(final_completion(&expected, outcome(expected.clone(), false, None)).is_err());
        assert!(
            final_completion(
                &expected,
                outcome(expected.clone(), true, Some("route cleanup remains".into()))
            )
            .is_err()
        );
    }
}
