//! Subnet presentation state. The service adapter must retain all entered work.
//! Rendering, refresh and restored presentation never authorize activation.
use super::{Element, Length, column, row, text};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Context {
    pub account: String,
    pub provider_generation: u64,
    pub router: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    context: Context,
    sequence: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PollTicket {
    stamp: Stamp,
    sequence: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Prefix {
    pub canonical: String,
    pub expires_at: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct IncomingRequest {
    pub session: String,
    pub prefix: String,
    pub expires_at: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Availability {
    Loading,
    Unconfigured,
    Unavailable(String),
    RecoveryRequired(String),
    Configured {
        prefixes: Vec<Prefix>,
        review_available: bool,
        incoming: Vec<IncomingRequest>,
        local_publication: bool,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Preparing,
    WaitingPeer,
    Negotiating,
    NegotiatedNoNative,
    AwaitingConsent,
    Prepared,
    EnabledReceipt,
    NativeClosed,
    Stopping,
    CleanupPending,
}
impl Phase {
    fn label(&self) -> &'static str {
        match self {
            Self::Preparing => "Preparing subnet connection",
            Self::WaitingPeer => "Waiting for the selected router",
            Self::Negotiating => "Negotiating subnet access",
            Self::NegotiatedNoNative => "Session negotiated; router forwarding is unavailable",
            Self::AwaitingConsent => "Waiting for system authorization",
            Self::Prepared => "Preparing the selected-prefix route",
            Self::EnabledReceipt => "Local route enabled; remote routing is not verified",
            Self::NativeClosed => "Local route closed; finishing session cleanup",
            Self::Stopping => "Stopping subnet access",
            Self::CleanupPending => "Subnet cleanup needs attention",
        }
    }
}
#[derive(Clone, Debug)]
pub(super) struct Observation {
    pub router_notice: Option<String>,
    pub phase: Phase,
    pub operation_error: Option<String>,
    pub cleanup_error: Option<String>,
}
/// Final coordinator outcome read from the original owner after its whole join,
/// not the last UI poll. Cleanup success and operation success are independent.
#[derive(Clone, Debug, Default)]
pub(super) struct Completion {
    pub operation_error: Option<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct ReviewText {
    pub kind: ReviewKind,
    pub title: String,
    pub details: Vec<String>,
    pub confirm: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewKind {
    Setup,
    Connection,
    Decline { applied: bool },
}
struct Review<R> {
    capability: R,
    text: ReviewText,
}
struct Operation<R> {
    stamp: Stamp,
    kind: ReviewKind,
    original_review: R,
    observation: Observation,
    stop_requested: bool,
    join_pending: bool,
}
struct LastOutcome {
    stamp: Stamp,
    kind: ReviewKind,
    operation_error: Option<String>,
}
/// These are frontend intents, not invented service APIs. The eventual adapter
/// binds each intent to the original retained service owner before awaiting it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Refresh(Stamp),
    ReviewSetup(Stamp),
    ReviewRecovery(Stamp),
    ReviewPrefix(Stamp, String),
    ReviewPermission(Stamp, String),
    ReviewIncoming(Stamp, String),
    ReviewIncomingAccess(Stamp, String),
    Confirm(Stamp),
    Cancel(Stamp),
    Stop(Stamp),
    RetryCleanup(Stamp),
    DismissOutcome(Stamp),
}
pub(super) struct State<R> {
    context: Context,
    sequence: u64,
    poll: u64,
    pending_poll: Option<PollTicket>,
    review_pending: Option<Stamp>,
    confirm_pending: Option<Stamp>,
    availability: Availability,
    review: Option<Review<R>>,
    operation: Option<Operation<R>>,
    last_outcome: Option<LastOutcome>,
    error: Option<String>,
    stale: bool,
    retiring: bool,
}
impl<R: Clone> State<R> {
    pub(super) fn new(context: Context) -> Self {
        Self {
            context,
            sequence: 0,
            poll: 0,
            pending_poll: None,
            review_pending: None,
            confirm_pending: None,
            availability: Availability::Loading,
            review: None,
            operation: None,
            last_outcome: None,
            error: None,
            stale: false,
            retiring: false,
        }
    }
    fn stamp(&self) -> Stamp {
        Stamp {
            context: self.context.clone(),
            sequence: self.sequence,
        }
    }
    fn current(&self, stamp: &Stamp) -> bool {
        *stamp == self.stamp()
    }
    fn advance(&mut self) -> Option<Stamp> {
        let next = self.sequence.checked_add(1)?;
        self.sequence = next;
        Some(self.stamp())
    }
    fn editable(&self) -> bool {
        !self.retiring
            && self.operation.is_none()
            && self.review_pending.is_none()
            && self.confirm_pending.is_none()
    }
    /// At most one status reconciliation. A failed poll preserves prior data.
    pub(super) fn begin_refresh(&mut self, stamp: &Stamp) -> Option<PollTicket> {
        if !self.current(stamp) || self.retiring || self.pending_poll.is_some() {
            return None;
        }
        self.poll = self.poll.checked_add(1)?;
        let ticket = PollTicket {
            stamp: self.stamp(),
            sequence: self.poll,
        };
        self.pending_poll = Some(ticket.clone());
        Some(ticket)
    }
    pub(super) fn refreshed(&mut self, ticket: PollTicket, result: Result<Availability, String>) {
        if self.pending_poll.as_ref() != Some(&ticket) {
            return;
        }
        self.pending_poll = None;
        if !self.current(&ticket.stamp) || self.retiring {
            return;
        }
        match result {
            Ok(value) => {
                self.availability = value;
                self.error = None;
                self.stale = false;
            }
            Err(error) => {
                self.error = Some(error);
                self.stale = true;
            }
        }
        // A policy snapshot never settles an operation or its cleanup latch.
    }
    pub(super) fn begin_review(&mut self, action: &Action) -> Option<Stamp> {
        if !self.editable() {
            return None;
        }
        let admitted = match action {
            Action::ReviewRecovery(stamp) => {
                self.current(stamp)
                    && matches!(self.availability, Availability::RecoveryRequired(_))
            }
            Action::ReviewSetup(stamp) => {
                self.current(stamp) && self.availability == Availability::Unconfigured
            }
            Action::ReviewPermission(stamp, prefix) => {
                self.current(stamp)
                    && matches!(
                &self.availability, Availability::Configured { prefixes, .. } if prefixes.iter().any(|row| &row.canonical == prefix))
            }
            Action::ReviewPrefix(stamp, prefix) => {
                self.current(stamp)
                    && matches!(
                &self.availability, Availability::Configured { prefixes, review_available: true, .. }
                if prefixes.iter().any(|row| &row.canonical == prefix))
            }
            Action::ReviewIncoming(stamp, session)
            | Action::ReviewIncomingAccess(stamp, session) => {
                self.current(stamp)
                    && !self.stale
                    && matches!(
                &self.availability, Availability::Configured { incoming, .. }
                if incoming.iter().any(|request| &request.session == session))
            }
            _ => false,
        };
        if !admitted {
            return None;
        }
        let stamp = self.advance()?;
        self.review = None;
        self.error = None;
        self.review_pending = Some(stamp.clone());
        Some(stamp)
    }
    pub(super) fn reviewed(&mut self, stamp: &Stamp, result: Result<(R, ReviewText), String>) {
        if self.review_pending.as_ref() != Some(stamp) {
            return;
        }
        self.review_pending = None;
        if !self.current(stamp) || self.retiring {
            return;
        }
        match result {
            Ok((capability, text)) => self.review = Some(Review { capability, text }),
            Err(error) => self.error = Some(error),
        }
    }
    pub(super) fn cancel_review(&mut self, stamp: &Stamp) {
        if !self.current(stamp) || self.operation.is_some() {
            return;
        }
        if self.advance().is_none() {
            return;
        }
        // The read-only review Task is still retained until its completion.
        self.review = None;
    }
    /// The adapter must publish/retain the operation before its first await.
    /// Any rejected/unknown start still requires an explicit completion below.
    pub(super) fn confirm(&mut self, stamp: &Stamp) -> Option<(Stamp, R)> {
        if !self.current(stamp) || !self.editable() || self.review.is_none() {
            return None;
        }
        let stamp = self.advance()?;
        let review = self.review.take()?;
        self.confirm_pending = Some(stamp.clone());
        if review.text.kind != ReviewKind::Setup {
            self.last_outcome = None;
        }
        self.operation = Some(Operation {
            stamp: stamp.clone(),
            kind: review.text.kind,
            original_review: review.capability.clone(),
            observation: Observation {
                router_notice: None,
                phase: Phase::Preparing,
                operation_error: None,
                cleanup_error: None,
            },
            stop_requested: false,
            join_pending: false,
        });
        Some((stamp, review.capability))
    }
    /// Drain the exact entered confirmation Task, including a rejected result.
    /// Delivery alone neither recreates an owner nor proves cleanup completed.
    pub(super) fn confirmation_returned(&mut self, stamp: &Stamp, result: Result<(), String>) {
        if self.confirm_pending.as_ref() != Some(stamp) {
            return;
        }
        self.confirm_pending = None;
        if result.is_ok() {
            if let Some(owned) = self
                .operation
                .as_mut()
                .filter(|owned| owned.stamp == *stamp)
            {
                if matches!(owned.kind, ReviewKind::Decline { .. }) {
                    owned.kind = ReviewKind::Decline { applied: true };
                }
            } else if let Some(last) = self
                .last_outcome
                .as_mut()
                .filter(|last| last.stamp == *stamp)
                && matches!(last.kind, ReviewKind::Decline { .. })
            {
                last.kind = ReviewKind::Decline { applied: true };
            }
        }
        if let Err(error) = result {
            if let Some(owned) = self
                .operation
                .as_mut()
                .filter(|owned| owned.stamp == *stamp)
            {
                owned.observation.operation_error.get_or_insert(error);
            } else if let Some(last) = self
                .last_outcome
                .as_mut()
                .filter(|last| last.stamp == *stamp)
            {
                last.operation_error.get_or_insert(error);
            }
        }
    }
    /// Clones of the real service review share its original cancellation/owner
    /// cell. The adapter stops that cell while confirmation is still pending.
    pub(super) fn original_review(&self, stamp: &Stamp) -> Option<&R> {
        self.operation
            .as_ref()
            .filter(|owned| owned.stamp == *stamp)
            .map(|owned| &owned.original_review)
    }
    /// Setup completion is not a connection or a route. The adapter calls this
    /// only when the entered setup mutation has actually returned, never on a
    /// canceled future or an unknown result. A fresh setup snapshot is still due.
    pub(super) fn setup_completed(&mut self, stamp: &Stamp, result: Result<(), String>) {
        if !self
            .operation
            .as_ref()
            .is_some_and(|owned| owned.stamp == *stamp && owned.kind == ReviewKind::Setup)
        {
            return;
        }
        self.confirmation_returned(stamp, result.clone());
        self.operation = None;
        self.availability = Availability::Loading;
        self.error = result.err();
    }
    pub(super) fn observe(&mut self, stamp: &Stamp, mut observation: Observation) {
        let Some(owned) = self
            .operation
            .as_mut()
            .filter(|owned| owned.stamp == *stamp)
        else {
            return;
        };
        if owned.stop_requested && observation.phase != Phase::CleanupPending {
            observation.phase = Phase::Stopping;
        }
        // A poll cannot erase an earlier failed join.
        if owned.observation.cleanup_error.is_some() {
            observation.cleanup_error = owned.observation.cleanup_error.clone();
            observation.phase = Phase::CleanupPending;
        }
        if observation.operation_error.is_none() {
            observation.operation_error = owned.observation.operation_error.clone();
        }
        if owned.stop_requested || observation.phase != Phase::EnabledReceipt {
            observation.router_notice = None;
        }
        owned.observation = observation;
    }
    /// Immediate Stop is independent of status polling and review Tasks.
    /// Return the original operation stamp, never the currently selected device.
    pub(super) fn request_stop(&mut self) -> Option<Stamp> {
        self.review = None;
        let owned = self.operation.as_mut()?;
        owned.stop_requested = true;
        owned.observation.phase = Phase::Stopping;
        owned.observation.router_notice = None;
        // Entered setup has no route/session owner; retain its Task to completion.
        (owned.kind != ReviewKind::Setup).then(|| owned.stamp.clone())
    }
    /// UI admission and tests share the exact original-owner predicate.
    /// Status polls and the currently displayed context cannot replace it.
    pub(super) fn stop_allowed(&self, action: &Action) -> bool {
        let stamp = match action {
            Action::Stop(stamp) | Action::RetryCleanup(stamp) => stamp,
            _ => return false,
        };
        self.operation
            .as_ref()
            .is_some_and(|owned| owned.stamp == *stamp)
    }
    pub(super) fn begin_join(&mut self, stamp: &Stamp) -> bool {
        let Some(owned) = self
            .operation
            .as_mut()
            .filter(|owned| owned.stamp == *stamp)
        else {
            return false;
        };
        if owned.kind == ReviewKind::Setup || !owned.stop_requested || owned.join_pending {
            return false;
        }
        owned.join_pending = true;
        true
    }
    /// Called only after the entire coordinator joins: native child/ledger,
    /// packet worker and exact SessionRecord cleanup. Native Closed is not enough.
    pub(super) fn joined(&mut self, stamp: &Stamp, result: Result<Completion, String>) {
        let Some(owned) = self
            .operation
            .as_mut()
            .filter(|owned| owned.stamp == *stamp && owned.join_pending)
        else {
            return;
        };
        owned.join_pending = false;
        match result {
            Ok(completion) => {
                self.last_outcome = Some(LastOutcome {
                    stamp: owned.stamp.clone(),
                    kind: owned.kind,
                    operation_error: completion
                        .operation_error
                        .or_else(|| owned.observation.operation_error.clone()),
                });
                self.operation = None;
            }
            Err(error) => {
                owned.observation.phase = Phase::CleanupPending;
                owned.observation.cleanup_error = Some(error);
            }
        }
    }
    /// Only the service's exact-review NotEntered recovery result permits this:
    /// a missing handle or a failed confirmation alone does not.
    pub(super) fn not_entered(&mut self, stamp: &Stamp, completion: Completion) {
        if self.confirm_pending.as_ref() == Some(stamp) {
            return;
        }
        let Some(owned) = self
            .operation
            .as_ref()
            .filter(|owned| owned.stamp == *stamp)
        else {
            return;
        };
        self.last_outcome = Some(LastOutcome {
            stamp: stamp.clone(),
            kind: owned.kind,
            operation_error: completion
                .operation_error
                .or_else(|| owned.observation.operation_error.clone()),
        });
        self.operation = None;
    }
    pub(super) fn dismiss_outcome(&mut self, stamp: &Stamp) {
        if self.confirm_pending.as_ref() == Some(stamp) {
            return;
        }
        if self
            .last_outcome
            .as_ref()
            .is_some_and(|last| last.stamp == *stamp)
        {
            self.last_outcome = None;
        }
    }
    pub(super) fn retire(&mut self) -> Option<Stamp> {
        self.retiring = true;
        self.review = None;
        self.request_stop()
    }
    pub(super) fn quiescent(&self) -> bool {
        self.operation.is_none()
            && self.review_pending.is_none()
            && self.pending_poll.is_none()
            && self.confirm_pending.is_none()
    }
    /// Stable semantic focus keys: refreshing status does not replace controls.
    pub(super) fn focus_key(&self, action: &str) -> String {
        format!(
            "subnet:{}:{}:{}:{}",
            self.context.account, self.context.provider_generation, self.context.router, action
        )
    }
}

/// Controls are mapped through the existing management semantic wrapper by the
/// app integration; the callback receives the same stamped Action as the widget.
pub(super) fn view<'a, R: Clone + 'a, M: Clone + 'a>(
    state: &'a State<R>,
    control: impl Fn(String, String, Option<Action>) -> Element<'a, M>,
) -> Element<'a, M> {
    let stamp = state.stamp();
    let wrap = |value: String| {
        text(value)
            .size(13)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
    };
    let mut body = column![text("Subnet access").size(16)].spacing(8);
    if let Some(owned) = &state.operation {
        let label = match owned.kind {
            ReviewKind::Setup => "Finishing the reviewed setup action",
            ReviewKind::Decline { .. } if owned.observation.cleanup_error.is_some() => {
                "Request decision cleanup needs attention"
            }
            ReviewKind::Decline { .. } if owned.stop_requested => {
                "Finishing the stopped request decision"
            }
            ReviewKind::Decline { .. } => "Finishing the subnet request decision",
            _ => owned.observation.phase.label(),
        };
        body = body.push(wrap(label.into()));
        if let Some(notice) = &owned.observation.router_notice {
            body = body.push(wrap(notice.clone()));
            body = body.push(wrap("Centeral tracks up to 1,024 connections during this session, including connections that have ended. When full, Stop and wait for cleanup to finish, then review a new session. Stopping interrupts existing connections; Centeral will not restart automatically.".into()));
        }
        if let Some(error) = &owned.observation.operation_error {
            let label = if matches!(owned.kind, ReviewKind::Decline { .. }) {
                "Request decision"
            } else {
                "Connection"
            };
            body = body.push(wrap(format!("{label}: {error}")));
        }
        if let Some(error) = &owned.observation.cleanup_error {
            body = body.push(wrap(format!("Cleanup: {error}")));
        }
        let (key, label, action) = if owned.observation.cleanup_error.is_some() {
            (
                "retry",
                "Retry cleanup",
                Action::RetryCleanup(owned.stamp.clone()),
            )
        } else {
            (
                "stop",
                if matches!(owned.kind, ReviewKind::Decline { .. }) {
                    "Stop decision"
                } else {
                    "Stop subnet access"
                },
                Action::Stop(owned.stamp.clone()),
            )
        };
        if owned.kind != ReviewKind::Setup {
            body = body.push(control(
                state.focus_key(key),
                label.into(),
                (!owned.join_pending).then_some(action),
            ));
        }
    } else if let Some(review) = &state.review {
        body = body.push(wrap(review.text.title.clone()));
        for detail in &review.text.details {
            body = body.push(wrap(detail.clone()));
        }
        body = body.push(
            row![
                control(
                    state.focus_key("cancel"),
                    "Cancel".into(),
                    Some(Action::Cancel(stamp.clone()))
                ),
                control(
                    state.focus_key("confirm"),
                    review.text.confirm.clone(),
                    (!state.retiring).then_some(Action::Confirm(stamp.clone()))
                ),
            ]
            .spacing(8),
        );
    } else if state.review_pending.is_some() {
        body = body
            .push(wrap("Preparing the subnet review".into()))
            .push(control(
                state.focus_key("cancel"),
                "Cancel".into(),
                Some(Action::Cancel(stamp.clone())),
            ));
    } else if state.confirm_pending.is_some() {
        body = body.push(wrap("Finishing the original subnet operation".into()));
    } else {
        if state.stale {
            body = body.push(wrap(
                "Last known subnet information; refresh failed.".into(),
            ));
        }
        match &state.availability {
            Availability::Loading => body = body.push(wrap("Loading subnet information".into())),
            Availability::Unconfigured => {
                body = body.push(wrap(
                    "Subnet access is not configured on this device.".into(),
                ));
                body = body.push(control(
                    state.focus_key("setup"),
                    "Review setup".into(),
                    state
                        .editable()
                        .then_some(Action::ReviewSetup(stamp.clone())),
                ));
            }
            Availability::Unavailable(reason) => body = body.push(wrap(reason.clone())),
            Availability::RecoveryRequired(reason) => {
                body = body.push(wrap(format!("Saved subnet setup needs recovery: {reason}")));
                body = body.push(control(
                    state.focus_key("recovery"),
                    "Review saved cleanup".into(),
                    state
                        .editable()
                        .then_some(Action::ReviewRecovery(stamp.clone())),
                ));
            }
            Availability::Configured {
                prefixes,
                review_available,
                incoming,
                local_publication,
            } => {
                body = body.push(wrap("Incoming subnet requests from this device".into()));
                body = body.push(wrap("Review each request before allowing subnet access or declining it. Experimental; not production-ready.".into()));
                if !local_publication {
                    body = body.push(wrap("Incoming review requires current local subnet settings. Device linking alone does not grant subnet access. Save and send the exact local subnet settings below before requesting access.".into()));
                } else if incoming.is_empty() {
                    body = body.push(wrap(
                        "No currently reviewable incoming subnet requests.".into(),
                    ));
                }
                for request in incoming {
                    body = body.push(wrap(format!(
                        "Requested subnet: {}; {}",
                        request.prefix, request.expires_at
                    )));
                    body = body.push(control(
                        state.focus_key(&format!("incoming-access:{}", request.session)),
                        format!("Review access to {}", request.prefix),
                        (state.editable() && !state.stale).then_some(Action::ReviewIncomingAccess(
                            stamp.clone(),
                            request.session.clone(),
                        )),
                    ));
                    body = body.push(control(
                        state.focus_key(&format!("incoming:{}", request.session)),
                        format!("Review request for {}", request.prefix),
                        (state.editable() && !state.stale).then_some(Action::ReviewIncoming(
                            stamp.clone(),
                            request.session.clone(),
                        )),
                    ));
                }
                if !review_available {
                    body = body.push(wrap("Local connection review is unavailable.".into()));
                }
                if prefixes.is_empty() {
                    body = body.push(wrap(
                        if state.stale {
                            "No advertised subnets in the last successful refresh."
                        } else {
                            "No current advertised subnets."
                        }
                        .into(),
                    ));
                }
                for prefix in prefixes {
                    body = body.push(wrap(format!(
                        "{}; expires {}",
                        prefix.canonical, prefix.expires_at
                    )));
                    body = body.push(control(
                        state.focus_key(&format!("review:{}", prefix.canonical)),
                        format!("Review setup for {}", prefix.canonical),
                        (state.editable() && *review_available).then_some(Action::ReviewPrefix(
                            stamp.clone(),
                            prefix.canonical.clone(),
                        )),
                    ));
                    body = body.push(control(
                        state.focus_key(&format!("permission:{}", prefix.canonical)),
                        format!("Review permission for {}", prefix.canonical),
                        state.editable().then_some(Action::ReviewPermission(
                            stamp.clone(),
                            prefix.canonical.clone(),
                        )),
                    ));
                }
            }
        }
    }
    if let Some(last) = &state.last_outcome {
        if last.stamp.context.router != state.context.router {
            body = body.push(wrap(format!(
                "Previous device: {}",
                last.stamp.context.router
            )));
        }
        let label = match (&last.kind, &last.operation_error) {
            (ReviewKind::Decline { .. }, Some(error)) => {
                format!("Subnet request decision failed: {error}. Cleanup completed.")
            }
            (ReviewKind::Decline { applied: true }, None) => {
                "Request declined locally. Session cleanup completed.".into()
            }
            (ReviewKind::Decline { applied: false }, None) => {
                "Subnet request decision ended without confirmed rejection. Cleanup completed."
                    .into()
            }
            (_, Some(error)) => {
                format!("Previous subnet connection failed: {error}. Cleanup completed.")
            }
            (_, None) => "Previous subnet connection stopped. Cleanup completed.".into(),
        };
        body = body.push(wrap(label)).push(control(
            state.focus_key("dismiss-outcome"),
            "Dismiss previous result".into(),
            (state.confirm_pending.as_ref() != Some(&last.stamp))
                .then_some(Action::DismissOutcome(last.stamp.clone())),
        ));
    }
    if let Some(error) = &state.error {
        body = body.push(wrap(format!("Subnet access: {error}")));
    }
    body = body.push(control(
        state.focus_key("refresh"),
        "Refresh subnet information".into(),
        (!state.retiring && state.pending_poll.is_none()).then_some(Action::Refresh(stamp)),
    ));
    body.into()
}

#[path = "subnet_app_adapter.rs"]
mod adapter;
pub(super) use adapter::{
    Message, Owner, SemanticTarget, cleanup_available, cleanup_error, cleanup_view, is_quiescent,
    provider_started, resolve_semantic, retire, retry_cleanup, semantic_target, subscription,
    update, view_panel,
};
pub(crate) use adapter::{PublicationFieldTarget, publication_changes_field};

#[cfg(test)]
pub(super) use adapter::{
    PublicationProjection, RenderProjection, publication_preview_action,
    set_publication_projection, set_render_projection,
};

#[cfg(test)]
#[path = "subnet_app_tests.rs"]
mod tests;
