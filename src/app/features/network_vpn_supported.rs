use super::super::{Context, network_vpn_core as core};
use crate::app::{
    keyboard,
    semantics::{self, Accessibility, Metadata, Target},
};
use iced::{Element, Subscription, Task};
use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[path = "network_vpn_view.rs"]
mod presentation;

#[derive(Clone, Debug)]
pub enum Review {
    Connect {
        exit: core::ExitIdentity,
        require_ipv6: bool,
        system_dns: Option<centeral_vpn::client::SystemDnsReview>,
    },
    Host {
        request: core::HostRequest,
        dns: Option<core::HostDnsReview>,
        enable_ipv6: bool,
    },
}
#[derive(Clone, Debug)]
pub enum Action {
    Refresh,
    CheckOwnDevices,
    OpenDevices,
    SelectExit(core::ExitIdentity),
    ReviewConnect,
    ReviewHost(core::HostRequest),
    SetPrivate(bool),
    SetDns(bool),
    SetDuration(u16),
    ConfirmReview,
    CancelReview,
    SetClientIpv6(bool),
    SetHostIpv6(bool),
    StartHosting,
    StopHosting,
    Disconnect,
    Reject(core::HostRequest),
    RetryCleanup,
    DismissError,
    ToggleSetupDetails,
}
#[derive(Clone, Debug)]
pub struct CloseAttempt(std::sync::Arc<()>);

impl CloseAttempt {
    fn new() -> Self {
        Self(std::sync::Arc::new(()))
    }
    fn same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Action {
        epoch: u64,
        revision: u64,
        action: Action,
    },
    Tick(u64),
    Opened {
        request: u64,
        result: Result<core::Engine, String>,
    },
    Completed {
        request: u64,
        result: Result<(), String>,
    },
    Closed {
        request: u64,
        attempt: CloseAttempt,
        result: Result<(), String>,
    },
    OrphanClosed {
        request: u64,
        attempt: CloseAttempt,
        result: Result<(), String>,
    },
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Open,
    Command,
    Close,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingAction {
    Connect,
    CheckOwnDevices,
    StartHosting,
    Approve,
}

#[derive(Default)]
pub struct State {
    desired: Option<Context>,
    current: Option<Context>,
    engine: Option<core::Engine>,
    orphans: BTreeMap<u64, core::Engine>,
    pending: Option<(u64, Job)>,
    close_attempt: Option<CloseAttempt>,
    pending_action: Option<PendingAction>,
    sequence: u64,
    epoch: u64,
    revision: u64,
    // Sticky: a saturated scalar must never validate an earlier UI action.
    identity_exhausted: bool,
    picker_visible: bool,
    discovery: Option<(u64, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    retiring: bool,
    needs_retry: bool,
    pub(super) snapshot: core::Snapshot,
    pub(super) selected_exit: Option<core::ExitIdentity>,
    pub(super) review: Option<Review>,
    pub(super) allow_private: bool,
    pub(super) allow_dns: bool,
    pub(super) host_ipv6_draft: bool,
    pub(super) duration_minutes: u16,
    pub(super) error: Option<String>,
    pub(super) setup_details_open: bool,
    shutdown_error: Option<String>,
}
impl State {
    fn exhaust_identity(&mut self, detail: &str) {
        self.identity_exhausted = true;
        self.retiring |= self.current.is_some() || self.pending.is_some() || self.engine.is_some();
        self.clear_discovery();
        self.error.get_or_insert_with(|| detail.into());
        if let Some(engine) = &self.engine {
            engine.request_stop();
        }
    }
    fn next(&mut self, job: Job) -> Option<u64> {
        let Some(sequence) = self.sequence.checked_add(1) else {
            let error = "VPN operation identity exhausted; the original owner is retained.";
            self.exhaust_identity(error);
            if self.engine.is_some() {
                self.shutdown_error.get_or_insert_with(|| error.into());
            }
            self.needs_retry = true;
            return None;
        };
        self.sequence = sequence;
        self.pending = Some((self.sequence, job));
        Some(self.sequence)
    }
    fn take(&mut self, request: u64, job: Job) -> bool {
        if self.pending == Some((request, job)) {
            self.pending = None;
            true
        } else {
            false
        }
    }
    fn begin_close(&mut self, request: u64) -> CloseAttempt {
        let attempt = CloseAttempt::new();
        // The numeric request marks UI busy state (or the orphan map key).
        // Only this allocation identifies the close receipt, including retries
        // after ordinary operation IDs have been exhausted.
        self.pending = Some((request, Job::Close));
        self.close_attempt = Some(attempt.clone());
        attempt
    }
    fn take_close(&mut self, request: u64, attempt: &CloseAttempt) -> bool {
        if !self
            .close_attempt
            .as_ref()
            .is_some_and(|owned| owned.same(attempt))
            || !self.take(request, Job::Close)
        {
            return false;
        }
        self.close_attempt = None;
        true
    }
    pub(super) fn ready(&self) -> bool {
        !self.identity_exhausted
            && self.desired.is_some()
            && self.current == self.desired
            && self.engine.is_some()
            && self.pending.is_none()
            && self.close_attempt.is_none()
            && !self.retiring
            && !self.needs_retry
            && self.orphans.is_empty()
    }
    pub(super) fn action(&self, action: Action) -> Message {
        Message::Action {
            epoch: self.epoch,
            revision: self.revision,
            action,
        }
    }
    pub(super) fn discovery_result(&self) -> Option<&core::AvailabilityWave> {
        let (id, _) = self.discovery.as_ref()?;
        self.snapshot
            .discovery_result
            .as_ref()
            .filter(|result| result.id == *id)
    }
    pub(super) fn checking_devices(&self) -> bool {
        self.discovery.is_some() && self.pending_action == Some(PendingAction::CheckOwnDevices)
    }
    fn clear_discovery(&mut self) {
        if let Some((_, cancel)) = self.discovery.take() {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn changed(&mut self) {
        match self.revision.checked_add(1) {
            Some(revision) => self.revision = revision,
            None => self.exhaust_identity("VPN view identity exhausted; new actions are disabled until the workspace restarts."),
        }
    }
    fn refresh_snapshot(&mut self) {
        if let Some(engine) = &self.engine
            && self.current == self.desired
            && !self.retiring
        {
            self.apply_snapshot(engine.snapshot());
        }
    }
    fn apply_snapshot(&mut self, snapshot: core::Snapshot) {
        if self.snapshot != snapshot {
            if self.snapshot.discovery_targets != snapshot.discovery_targets {
                self.clear_discovery();
            }
            if self.snapshot.host_stops_completed != snapshot.host_stops_completed {
                self.host_ipv6_draft = false;
            }
            self.snapshot = snapshot;
            self.changed();
        }
    }
}
pub(super) fn connection_request_pending(state: &State) -> bool {
    state.pending_action == Some(PendingAction::Connect)
}
pub(super) fn hosting_request_pending(state: &State) -> bool {
    matches!(
        state.pending_action,
        Some(PendingAction::StartHosting | PendingAction::Approve)
    )
}
pub fn is_user_action(message: &Message) -> bool {
    matches!(message, Message::Action { .. })
}
pub fn opens_devices(state: &State, message: &Message) -> bool {
    matches!(message, Message::Action { epoch, revision, action: Action::OpenDevices }
        if *epoch == state.epoch && *revision == state.revision
            && action_enabled(state, &Action::OpenDevices))
}
pub fn semantic_revision(state: &State) -> u64 {
    state.revision
}
pub fn review_open(state: &State) -> bool {
    state.review.is_some()
}
pub fn keyboard_focus_scope(state: &State) -> Option<iced::widget::Id> {
    state
        .review
        .is_some()
        .then(|| iced::widget::Id::from(control_id(state, "review")))
}
pub fn dismiss_review(state: &mut State) -> Task<Message> {
    if state.review.is_none() {
        return Task::none();
    }
    let message = state.action(Action::CancelReview);
    update(state, message)
}

pub fn set_picker_visible(state: &mut State, visible: bool) {
    if state.picker_visible != visible {
        state.picker_visible = visible;
        if !visible {
            state.clear_discovery();
        }
        state.changed();
    }
}

pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    if state.desired == context {
        return Task::none();
    }
    match state.epoch.checked_add(1) {
        Some(epoch) => state.epoch = epoch,
        None => state.exhaust_identity("VPN context identity exhausted; new actions are disabled until the workspace restarts."),
    }
    state.clear_discovery();
    state.desired = context;
    state.retiring |= state.current.is_some() || state.pending.is_some();
    state.needs_retry = false;
    state.selected_exit = None;
    state.review = None;
    state.allow_private = false;
    state.allow_dns = false;
    state.host_ipv6_draft = false;
    state.duration_minutes = 15;
    if !state.identity_exhausted {
        state.error = None;
    }
    state.setup_details_open = false;
    state.snapshot = core::Snapshot::default();
    state.snapshot.loading =
        state.desired.is_some() || state.current.is_some() || state.pending.is_some();
    if let Some(engine) = &state.engine {
        engine.request_stop();
    }
    state.changed();
    drive(state)
}
pub fn suspend_context(state: &mut State) -> Task<Message> {
    set_context(state, None)
}
pub fn is_quiescent(state: &State) -> bool {
    state.engine.is_none()
        && state.pending.is_none()
        && state.close_attempt.is_none()
        && state.current.is_none()
        && state.orphans.is_empty()
}
pub fn shutdown_error(state: &State) -> Option<&str> {
    state.shutdown_error.as_deref()
}
pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    if state.pending.is_some() || state.close_attempt.is_some() {
        return Task::none();
    }
    // Only this explicit retry permits recovery of saved host approvals.
    // Automatic retirement merely stops and joins the retained owners.
    if let Some(engine) = &state.engine {
        engine.request_cleanup_retry();
    }
    for engine in state.orphans.values() {
        engine.request_cleanup_retry();
    }
    state.needs_retry = false;
    state.changed();
    let task = drive(state);
    // Keep the prior cleanup failure if no new owned wait could be admitted.
    if state.pending.is_some() {
        state.shutdown_error = None;
    }
    task
}
pub fn subscription(state: &State) -> Subscription<Message> {
    if state.engine.is_none() {
        return Subscription::none();
    }
    iced::time::every(Duration::from_millis(500))
        .with(state.epoch)
        .map(|(epoch, _)| Message::Tick(epoch))
}
pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::Action {
            epoch,
            revision,
            action,
        } => {
            if epoch != state.epoch || revision != state.revision || !action_enabled(state, &action)
            {
                return Task::none();
            }
            state.changed();
            if state.identity_exhausted {
                return drive(state);
            }
            return handle_action(state, action);
        }
        Message::Tick(epoch) => {
            if epoch == state.epoch {
                state.refresh_snapshot();
            }
            return if state.identity_exhausted {
                drive(state)
            } else {
                Task::none()
            };
        }
        Message::Opened { request, result } => {
            if !state.take(request, Job::Open) {
                if let Ok(engine) = result {
                    engine.request_stop();
                    state.orphans.insert(request, engine);
                }
            } else {
                match result {
                    Ok(engine) => {
                        if state.retiring || state.current != state.desired {
                            engine.request_stop();
                        }
                        state.engine = Some(engine);
                        state.refresh_snapshot();
                    }
                    Err(error) => {
                        let current_failure = !state.retiring && state.current == state.desired;
                        state.current = None;
                        if current_failure {
                            state.error = Some(error);
                            state.needs_retry = true;
                            state.snapshot.loading = false;
                        } else {
                            state.retiring = false;
                            state.needs_retry = false;
                        }
                    }
                }
            }
        }
        Message::Completed { request, result } => {
            if !state.take(request, Job::Command) {
                return Task::none();
            }
            state.pending_action = None;
            if let Err(error) = result
                && state.current == state.desired
                && !state.retiring
            {
                state.error = Some(error);
            }
            state.refresh_snapshot();
        }
        Message::Closed {
            request,
            attempt,
            result,
        } => {
            if !state.take_close(request, &attempt) {
                return Task::none();
            }
            match result {
                Ok(()) => {
                    state.engine = None;
                    state.current = None;
                    state.retiring = false;
                    state.shutdown_error = None;
                }
                Err(error) => {
                    state.shutdown_error = Some(error);
                    state.needs_retry = true;
                }
            }
        }
        Message::OrphanClosed {
            request,
            attempt,
            result,
        } => {
            if !state.take_close(request, &attempt) {
                return Task::none();
            }
            match result {
                Ok(()) => {
                    state.orphans.remove(&request);
                    state.shutdown_error = None;
                }
                Err(error) => {
                    state.shutdown_error = Some(error);
                    state.needs_retry = true;
                }
            }
        }
    }
    state.changed();
    drive(state)
}
fn drive(state: &mut State) -> Task<Message> {
    if state.pending.is_some() || state.close_attempt.is_some() || state.needs_retry {
        return Task::none();
    }
    if let Some((&request, engine)) = state.orphans.iter().next() {
        let engine = engine.clone();
        let attempt = state.begin_close(request);
        return Task::perform(async move { engine.shutdown().await }, move |result| {
            Message::OrphanClosed {
                request,
                attempt: attempt.clone(),
                result,
            }
        });
    }
    if let Some(engine) = state.engine.clone()
        && (state.retiring || state.current != state.desired || state.identity_exhausted)
    {
        engine.request_stop();
        let request = state.sequence;
        let attempt = state.begin_close(request);
        return Task::perform(async move { engine.shutdown().await }, move |result| {
            Message::Closed {
                request,
                attempt: attempt.clone(),
                result,
            }
        });
    }
    if state.engine.is_none() {
        state.current = None;
        state.retiring = false;
        if let Some(context) = state.desired.clone()
            && !state.identity_exhausted
        {
            let Some(request) = state.next(Job::Open) else {
                return Task::none();
            };
            state.current = Some(context.clone());
            return Task::perform(core::Engine::open(context), move |result| Message::Opened {
                request,
                result,
            });
        }
    }
    Task::none()
}
fn same_exit(a: &core::ExitIdentity, b: &core::ExitIdentity) -> bool {
    a.account_id == b.account_id && a.device_id == b.device_id
}
fn same_request(a: &core::HostRequest, b: &core::HostRequest) -> bool {
    a.session_id == b.session_id && a.account_id == b.account_id && a.device_id == b.device_id
}
fn review_live(state: &State) -> bool {
    match &state.review {
        Some(Review::Connect {
            exit, system_dns, ..
        }) => {
            state.snapshot.can_connect
                && matches!(
                    state.snapshot.client,
                    core::ClientPhase::Idle | core::ClientPhase::Failed
                )
                && state.snapshot.exits.iter().any(|row| same_exit(row, exit))
                && state
                    .snapshot
                    .system_dns_review(exit, std::time::Instant::now())
                    .as_ref()
                    == system_dns.as_ref()
        }
        Some(Review::Host {
            request,
            dns,
            enable_ipv6,
        }) => {
            state.snapshot.can_host
                && state.snapshot.host_enable_ipv6 == Some(*enable_ipv6)
                && dns == &state.snapshot.host_dns
                && (dns.is_none() || state.allow_dns)
                && state
                    .snapshot
                    .requests
                    .iter()
                    .any(|row| same_request(row, request))
        }
        None => false,
    }
}
pub(super) fn action_enabled(state: &State, action: &Action) -> bool {
    if state.identity_exhausted {
        return false;
    }
    if matches!(action, Action::OpenDevices) {
        return state.desired.is_some()
            && state.current == state.desired
            && !state.retiring
            && state.review.is_none()
            && !state.snapshot.loading
            && state.snapshot.exits.is_empty();
    }
    if matches!(action, Action::ToggleSetupDetails) {
        // Disclosure is a local read, including while this account's check is pending.
        return state.desired.is_some()
            && state.current == state.desired
            && !state.retiring
            && state.review.is_none()
            && (!state.snapshot.setup_issues.is_empty()
                || !state.snapshot.setup_unverified.is_empty());
    }
    if matches!(action, Action::DismissError) {
        return state.error.is_some();
    }
    if matches!(action, Action::CancelReview) {
        return state.review.is_some();
    }
    if matches!(action, Action::Refresh) && state.engine.is_none() {
        return state.desired.is_some() && state.pending.is_none() && state.orphans.is_empty();
    }
    let cleanup_owner = state.desired.is_some()
        && state.current == state.desired
        && state.engine.is_some()
        && !state.retiring
        && state.orphans.is_empty();
    match action {
        Action::StopHosting => {
            return cleanup_owner
                && (hosting_request_pending(state)
                    || state.snapshot.host != core::HostPhase::Disabled);
        }
        Action::Disconnect => {
            return cleanup_owner
                && (connection_request_pending(state)
                    || matches!(
                        state.snapshot.client,
                        core::ClientPhase::Connecting
                            | core::ClientPhase::WaitingForApproval
                            | core::ClientPhase::Configuring
                            | core::ClientPhase::Connected
                            | core::ClientPhase::Suspended
                            | core::ClientPhase::CleanupPending
                    ));
        }
        Action::RetryCleanup => {
            return cleanup_owner
                && state.snapshot.cleanup_pending
                && state.snapshot.cleanup_retryable;
        }
        _ => {}
    }
    if !state.ready() {
        return false;
    }
    match action {
        Action::SetPrivate(_) => matches!(
            state.review,
            Some(
                Review::Host { .. }
                    | Review::Connect {
                        system_dns: None,
                        ..
                    }
            )
        ),
        Action::SetClientIpv6(_) => {
            matches!(
                state.review,
                Some(Review::Connect {
                    system_dns: None,
                    ..
                })
            ) && review_live(state)
        }
        Action::SetDns(_) => matches!(&state.review, Some(Review::Host { dns: Some(_), .. })),
        Action::SetDuration(minutes) => state.review.is_some() && matches!(minutes, 15 | 60),
        Action::ConfirmReview => review_live(state) && matches!(state.duration_minutes, 15 | 60),
        Action::CheckOwnDevices => {
            state.picker_visible
                && state.review.is_none()
                && !state.snapshot.loading
                && !state.snapshot.cleanup_pending
                && matches!(
                    state.snapshot.client,
                    core::ClientPhase::Idle | core::ClientPhase::Failed
                )
                && !state.snapshot.discovery_targets.is_empty()
                && !state
                    .discovery_result()
                    .is_some_and(|wave| wave.checked() == 0)
        }
        Action::SelectExit(exit) => {
            state.review.is_none() && state.snapshot.exits.iter().any(|row| same_exit(row, exit))
        }
        Action::ReviewConnect => {
            state.review.is_none()
                && state.snapshot.can_connect
                && matches!(
                    state.snapshot.client,
                    core::ClientPhase::Idle | core::ClientPhase::Failed
                )
                && state
                    .selected_exit
                    .as_ref()
                    .is_some_and(|exit| state.snapshot.exits.iter().any(|row| same_exit(row, exit)))
        }
        Action::ReviewHost(request) | Action::Reject(request) => {
            state.review.is_none()
                && (!matches!(action, Action::ReviewHost(_))
                    || state.snapshot.host_enable_ipv6.is_some())
                && state
                    .snapshot
                    .requests
                    .iter()
                    .any(|row| same_request(row, request))
        }
        Action::SetHostIpv6(_) | Action::StartHosting => {
            state.review.is_none()
                && state.snapshot.host_enable_ipv6.is_none()
                && state.snapshot.can_host
                && state.snapshot.host == core::HostPhase::Disabled
        }
        Action::StopHosting => {
            state.review.is_none()
                && matches!(
                    state.snapshot.host,
                    core::HostPhase::Preparing
                        | core::HostPhase::Listening
                        | core::HostPhase::Active
                )
        }
        Action::Disconnect => {
            state.review.is_none()
                && matches!(
                    state.snapshot.client,
                    core::ClientPhase::Connecting
                        | core::ClientPhase::WaitingForApproval
                        | core::ClientPhase::Configuring
                        | core::ClientPhase::Connected
                        | core::ClientPhase::Suspended
                        | core::ClientPhase::CleanupPending
                )
        }
        Action::RetryCleanup => state.snapshot.cleanup_pending && state.snapshot.cleanup_retryable,
        Action::Refresh => state.review.is_none(),
        Action::DismissError
        | Action::CancelReview
        | Action::ToggleSetupDetails
        | Action::OpenDevices => true,
    }
}
fn focus_new_review(state: &State) -> Task<Message> {
    // The picker and each new review reuse the same scroll widget.
    // Reset the body before focusing the pinned Cancel action.
    iced::advanced::widget::operate(iced::advanced::widget::operation::scrollable::scroll_to(
        iced::widget::Id::new("network-vpn-content"),
        iced::advanced::widget::operation::scrollable::AbsoluteOffset {
            x: Some(0.0),
            y: Some(0.0),
        },
    ))
    .chain(keyboard::focus_if_present(control_id(
        state,
        "review-cancel",
    )))
}

fn handle_action(state: &mut State, action: Action) -> Task<Message> {
    // Cleanup signals bypass the ordinary command wait without replacing its
    // completion token or detaching the retained owner.
    if let Some(engine) = &state.engine {
        match action {
            Action::Disconnect => {
                engine.request_disconnect();
                return Task::none();
            }
            Action::StopHosting => {
                engine.request_stop_host();
                return Task::none();
            }
            Action::RetryCleanup => {
                engine.request_cleanup_retry();
                return Task::none();
            }
            _ => {}
        }
    }
    let command = match action {
        // The application handles navigation; it must never become a routing command.
        Action::OpenDevices => return Task::none(),
        Action::CheckOwnDevices => {
            let start = state
                .discovery_result()
                .map_or(0, core::AvailabilityWave::next);
            state.clear_discovery();
            let Some(id) = state.sequence.checked_add(1) else {
                state.exhaust_identity(
                    "VPN operation identity exhausted; the original owner is retained.",
                );
                return drive(state);
            };
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            state.discovery = Some((id, cancel.clone()));
            core::Command::DiscoverOwnAvailability { id, start, cancel }
        }
        Action::SelectExit(exit) => {
            state.selected_exit = Some(exit.clone());
            core::Command::ObserveExit(exit)
        }
        Action::ReviewConnect => {
            state.review = state.selected_exit.clone().map(|exit| Review::Connect {
                system_dns: state
                    .snapshot
                    .system_dns_review(&exit, std::time::Instant::now()),
                exit,
                require_ipv6: false,
            });
            state.allow_private = false;
            state.allow_dns = false;
            state.duration_minutes = 15;
            return focus_new_review(state);
        }
        Action::ReviewHost(request) => {
            let Some(enable_ipv6) = state.snapshot.host_enable_ipv6 else {
                state.error = Some(
                    "Host settings changed. Review the current host before approving access."
                        .into(),
                );
                return Task::none();
            };
            state.review = Some(Review::Host {
                request,
                dns: state.snapshot.host_dns.clone(),
                enable_ipv6,
            });
            state.allow_private = false;
            state.allow_dns = false;
            state.duration_minutes = 15;
            return focus_new_review(state);
        }
        Action::SetClientIpv6(value) => {
            if let Some(Review::Connect { require_ipv6, .. }) = &mut state.review {
                *require_ipv6 = value;
            }
            return Task::none();
        }
        Action::SetPrivate(value) => {
            state.allow_private = value;
            return Task::none();
        }
        Action::SetDns(value) => {
            state.allow_dns = value;
            return Task::none();
        }
        Action::SetDuration(value) => {
            state.duration_minutes = value;
            return Task::none();
        }
        Action::CancelReview => {
            let origin = match state.review.take() {
                Some(Review::Host { request, .. }) => format!("review-host:{}", request.session_id),
                _ => "review-connect".into(),
            };
            return keyboard::focus_if_present(control_id(state, &origin));
        }
        Action::ToggleSetupDetails => {
            state.setup_details_open = !state.setup_details_open;
            if state.setup_details_open {
                let close = control_id(state, "setup-details-close");
                // Reveal the first checks below the return control, rather than
                // leaving that control alone at the viewport's lower edge.
                return keyboard::focus_if_present(close.clone())
                    .chain(keyboard::scroll_page("network-vpn-content", true))
                    .chain(keyboard::focus_if_present(close));
            }
            return keyboard::focus_if_present(control_id(state, "setup-details"));
        }
        Action::DismissError => {
            state.error = None;
            return Task::none();
        }
        Action::ConfirmReview => {
            let access = if state.allow_private {
                core::Access::InternetAndPrivateNetworks
            } else {
                core::Access::InternetOnly
            };
            let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                state.error = Some(
                    "The system clock is unavailable. Check it before approving access.".into(),
                );
                return Task::none();
            };
            let Some(expires_at_unix_seconds) = now
                .as_secs()
                .checked_add(u64::from(state.duration_minutes) * 60)
            else {
                state.error = Some("The access expiry is outside the supported range.".into());
                return Task::none();
            };
            let Some(review) = state.review.take() else {
                state.error = Some("Open a current access review before confirming.".into());
                return Task::none();
            };
            match review {
                Review::Connect {
                    exit,
                    require_ipv6,
                    system_dns,
                } => core::Command::Connect {
                    exit,
                    require_ipv6,
                    system_dns,
                    access,
                    expires_at_unix_seconds,
                },
                Review::Host {
                    request,
                    dns,
                    enable_ipv6,
                } => core::Command::Approve {
                    enable_ipv6,
                    request,
                    access,
                    expires_at_unix_seconds,
                    dns_review: dns,
                },
            }
        }
        Action::Refresh if state.engine.is_none() => {
            state.needs_retry = false;
            state.error = None;
            return drive(state);
        }
        Action::Refresh => {
            state.clear_discovery();
            core::Command::Refresh
        }
        Action::SetHostIpv6(value) => {
            state.host_ipv6_draft = value;
            return Task::none();
        }
        Action::StartHosting => core::Command::StartHosting {
            enable_ipv6: state.host_ipv6_draft,
        },
        Action::StopHosting => core::Command::StopHosting,
        Action::Disconnect => core::Command::Disconnect,
        Action::Reject(request) => core::Command::Reject(request),
        Action::RetryCleanup => core::Command::RetryCleanup,
    };
    let Some(engine) = state.engine.clone() else {
        state.error = Some("The original VPN owner is unavailable.".into());
        return Task::none();
    };
    let Some(request) = state.next(Job::Command) else {
        return Task::none();
    };
    state.pending_action = match &command {
        core::Command::Connect { .. } => {
            state.clear_discovery();
            Some(PendingAction::Connect)
        }
        core::Command::DiscoverOwnAvailability { .. } => Some(PendingAction::CheckOwnDevices),
        core::Command::StartHosting { .. } => Some(PendingAction::StartHosting),
        core::Command::Approve { .. } => Some(PendingAction::Approve),
        _ => None,
    };
    state.error = None;
    // Bind the new intent synchronously; later cancellation must not be reset
    // when the runtime first polls the returned owned future.
    let work = engine.command(command);
    Task::perform(work, move |result| Message::Completed { request, result })
}
#[derive(Clone)]
pub struct SemanticTarget {
    context: Option<Context>,
    epoch: u64,
    revision: u64,
    action: Action,
}
pub fn resolve_semantic(state: &State, target: SemanticTarget) -> Option<Message> {
    (target.context == state.desired
        && target.epoch == state.epoch
        && target.revision == state.revision
        && action_enabled(state, &target.action))
    .then(|| state.action(target.action))
}
pub(super) fn control_id(state: &State, key: &str) -> String {
    format!("centeral-vpn:{}:{key}", state.epoch)
}
pub(super) fn control<'a>(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: String,
    action: Option<Action>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let metadata = match action.as_ref() {
        Some(Action::ToggleSetupDetails) => Metadata::menu(state.setup_details_open),
        Some(Action::SetHostIpv6(value)) => Metadata::radio(state.host_ipv6_draft == *value),
        Some(Action::SetClientIpv6(value)) => Metadata::radio(matches!(
            state.review, Some(Review::Connect { require_ipv6, .. }) if require_ipv6 == *value
        )),
        Some(Action::SetPrivate(value)) => Metadata::radio(state.allow_private == *value),
        Some(Action::SetDns(value)) => Metadata::radio(state.allow_dns == *value),
        Some(Action::SetDuration(value)) => Metadata::radio(state.duration_minutes == *value),
        Some(Action::SelectExit(exit)) => Metadata::item(
            state
                .selected_exit
                .as_ref()
                .is_some_and(|selected| same_exit(selected, exit)),
        ),
        _ => Metadata::button(),
    };
    let action = action.filter(|action| action_enabled(state, action));
    let target = action.as_ref().map(|action| {
        Target::NetworkVpn(SemanticTarget {
            context: state.desired.clone(),
            epoch: state.epoch,
            revision: state.revision,
            action: action.clone(),
        })
    });
    let id = iced::widget::Id::from(control_id(state, key));
    let inner = keyboard::keyboard_control_with_temporary_disable(
        id.clone(),
        action.map(|action| state.action(action)),
        state.pending.is_some() && state.current == state.desired,
        content,
    );
    semantics::control(owner, id, label, metadata, target, inner)
}
pub fn view<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    presentation::view(state, owner)
}

pub(super) fn readable<'a>(
    state: &State,
    key: &str,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(
        control_id(state, key),
        iced_winit::accessibility::TextRole::Status,
        value,
        announce,
        content,
    )
}

#[cfg(test)]
mod controller_regressions {
    use super::*;

    fn context(generation: u64) -> Context {
        Context {
            account_id: format!("{generation:02x}").repeat(32),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-fixture".into(),
            },
            config_dir: std::path::PathBuf::from("/unused/vpn-controller-fixture"),
        }
    }

    fn opening() -> (State, u64) {
        let context = context(1);
        let mut state = State {
            desired: Some(context.clone()),
            current: Some(context),
            epoch: 1,
            snapshot: core::Snapshot {
                exits: vec![core::ExitIdentity {
                    name: "Former account device".into(),
                    account_id: "ab".repeat(32),
                    device_id: "cd".repeat(32),
                }],
                requests: vec![core::HostRequest {
                    session_id: "former-request".into(),
                    account_id: "ab".repeat(32),
                    device_id: "ef".repeat(32),
                }],
                ..core::Snapshot::default()
            },
            ..State::default()
        };
        let request = state.next(Job::Open).unwrap();
        (state, request)
    }

    #[test]
    fn exhausted_context_keeps_pending_completion_and_blocks_replacement() {
        let (mut state, request) = opening();
        state.epoch = u64::MAX;
        assert_eq!(set_context(&mut state, Some(context(2))).units(), 0);
        assert!(state.identity_exhausted);
        assert!(state.pending == Some((request, Job::Open)));
        assert!(!is_quiescent(&state));
        assert_eq!(
            update(
                &mut state,
                Message::Opened {
                    request,
                    result: Err("Original open failed".into()),
                }
            )
            .units(),
            0
        );
        assert!(is_quiescent(&state));
        assert!(!action_enabled(&state, &Action::Refresh));
        assert!(state.pending.is_none());
    }

    #[test]
    fn exhausted_revision_rejects_previously_enabled_actions() {
        let mut state = State {
            revision: u64::MAX,
            review: Some(Review::Connect {
                exit: core::ExitIdentity {
                    name: "Fixture".into(),
                    account_id: "a".repeat(64),
                    device_id: "b".repeat(64),
                },
                require_ipv6: false,
                system_dns: None,
            }),
            ..State::default()
        };
        let old = state.action(Action::CancelReview);
        assert!(action_enabled(&state, &Action::CancelReview));
        state.changed();
        assert!(state.identity_exhausted);
        assert_eq!(update(&mut state, old).units(), 0);
        assert!(state.review.is_some());
        assert!(!action_enabled(&state, &Action::ConfirmReview));
    }

    #[test]
    fn superseded_open_failure_releases_old_context_and_admits_replacement_once() {
        let (mut state, old_request) = opening();
        state.snapshot.host_availability = Some((
            state.snapshot.exits[0].clone(),
            centeral_sdk::vpn::HostAvailabilityObservation {
                generation: 7,
                availability: centeral_sdk::vpn::HostAvailability::Accepting,
                valid_for_millis: 2_000,
                system_dns: None,
            },
            std::time::Instant::now() + Duration::from_secs(2),
        ));
        let replacement = context(2);
        assert_eq!(
            set_context(&mut state, Some(replacement.clone())).units(),
            0
        );
        assert!(state.snapshot.exits.is_empty() && state.snapshot.requests.is_empty());
        assert!(state.retiring);
        assert!(
            state.snapshot.host_availability.is_none(),
            "replacement cannot inherit the original Provider report"
        );
        let next = update(
            &mut state,
            Message::Opened {
                request: old_request,
                result: Err("Old endpoint unavailable".into()),
            },
        );
        assert_eq!(next.units(), 1, "replacement gets its own open future");
        assert_eq!(state.current, Some(replacement.clone()));
        assert_eq!(state.desired, Some(replacement));
        assert!(matches!(state.pending, Some((request, Job::Open)) if request > old_request));
        assert!(!state.needs_retry && !state.retiring && state.error.is_none());
        let pending = state.pending;
        let sequence = state.sequence;
        assert_eq!(
            update(
                &mut state,
                Message::Opened {
                    request: old_request,
                    result: Err("Late old failure".into())
                }
            )
            .units(),
            0
        );
        assert!(state.pending == pending && state.sequence == sequence && state.error.is_none());
        // Inspect admission only. Polling this Task would create a genuine actor
        // and belongs in the separate owned-engine integration fixture.
        drop(next);
    }

    #[test]
    fn logout_during_open_failure_closes_cleanly_but_current_failure_remains_retryable() {
        let (mut state, request) = opening();
        assert_eq!(set_context(&mut state, None).units(), 0);
        assert_eq!(
            update(
                &mut state,
                Message::Opened {
                    request,
                    result: Err("Retired endpoint unavailable".into())
                }
            )
            .units(),
            0
        );
        assert!(is_quiescent(&state));
        assert!(state.desired.is_none() && !state.needs_retry && state.error.is_none());
        assert!(state.snapshot.exits.is_empty() && state.snapshot.requests.is_empty());

        let (mut state, request) = opening();
        assert_eq!(
            update(
                &mut state,
                Message::Opened {
                    request,
                    result: Err("Current endpoint unavailable".into())
                }
            )
            .units(),
            0
        );
        assert!(state.needs_retry && state.pending.is_none());
        assert_eq!(state.error.as_deref(), Some("Current endpoint unavailable"));
        let retry_message = state.action(Action::Refresh);
        let retry = update(&mut state, retry_message);
        assert_eq!(retry.units(), 1);
        assert!(!state.needs_retry && state.error.is_none());
        assert!(matches!(state.pending, Some((next, Job::Open)) if next > request));
        drop(retry);
    }

    #[test]
    fn stale_revision_and_epoch_cannot_cancel_or_dismiss_a_current_review() {
        let request = core::HostRequest {
            session_id: "owned-request".into(),
            account_id: "ab".repeat(32),
            device_id: "cd".repeat(32),
        };
        let mut state = State {
            desired: Some(context(1)),
            epoch: 3,
            revision: 4,
            review: Some(Review::Host {
                request,
                dns: None,
                enable_ipv6: false,
            }),
            error: Some("Current error".into()),
            ..State::default()
        };
        let cancel = state.action(Action::CancelReview);
        let semantic = SemanticTarget {
            context: state.desired.clone(),
            epoch: state.epoch,
            revision: state.revision,
            action: Action::CancelReview,
        };
        state.changed();
        assert_eq!(update(&mut state, cancel).units(), 0);
        assert!(resolve_semantic(&state, semantic).is_none());
        assert!(state.review.is_some());
        let dismiss = state.action(Action::DismissError);
        state.epoch += 1;
        assert_eq!(update(&mut state, dismiss).units(), 0);
        assert_eq!(state.error.as_deref(), Some("Current error"));
        let current_cancel = state.action(Action::CancelReview);
        let focus = update(&mut state, current_cancel);
        assert_eq!(
            focus.units(),
            1,
            "current review cancellation returns a widget focus task"
        );
        assert!(state.review.is_none());
        assert_eq!(state.error.as_deref(), Some("Current error"));
        assert!(is_quiescent(&state));
        drop(focus);
    }
}

#[cfg(test)]
pub(crate) fn error_render_fixture() -> (State, SemanticTarget) {
    let state = State {
        epoch: 11,
        error: Some("Owned presentation error".into()),
        ..State::default()
    };
    let target = SemanticTarget {
        context: state.desired.clone(),
        epoch: state.epoch,
        revision: state.revision,
        action: Action::DismissError,
    };
    (state, target)
}

#[cfg(test)]
pub(crate) fn review_render_fixture() -> State {
    let request = core::HostRequest {
        session_id: "owned-presentation-request".into(),
        account_id: "ab".repeat(32),
        device_id: "cd".repeat(32),
    };
    State {
        epoch: 11,
        duration_minutes: 15,
        review: Some(Review::Host {
            request,
            dns: None,
            enable_ipv6: false,
        }),
        snapshot: core::Snapshot {
            setup_unverified: vec!["Owned setup explanation.\n".repeat(48)],
            ..core::Snapshot::default()
        },
        ..State::default()
    }
}

#[cfg(test)]
pub(crate) fn cleanup_semantic_fixture(owned: bool, failed: bool) -> State {
    // Presentation-only retained ownership/error projection: no Engine, endpoint,
    // task, or permission capability is created, and no retry is dispatched.
    State {
        current: owned.then(|| Context {
            account_id: "ab".repeat(32),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-cleanup-projection".into(),
            },
            config_dir: std::path::PathBuf::from("/unused/cleanup-projection"),
        }),
        retiring: owned,
        shutdown_error: failed.then(|| "Owned cleanup could not finish".into()),
        ..State::default()
    }
}

#[cfg(test)]
mod persisted_host_retry_regression {
    use super::*;

    #[tokio::test]
    async fn exhausted_request_ids_drain_then_run_shutdown_and_fence_retry_receipts() {
        use futures::StreamExt;
        let (engine, fixture) = core::host_recovery_signal_fixture();
        let context = Context {
            account_id: "a".repeat(64),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-fixture".into(),
            },
            config_dir: "/unused-owned-fixture".into(),
        };
        let mut state = State {
            desired: Some(context.clone()),
            current: Some(context),
            engine: Some(engine),
            pending: Some((17, Job::Command)),
            sequence: u64::MAX,
            ..State::default()
        };
        assert_eq!(state.next(Job::Command), None);
        assert!(state.pending == Some((17, Job::Command)));
        assert_eq!(set_context(&mut state, None).units(), 0);
        assert!(fixture.stop_requested());
        assert!(state.close_attempt.is_none());
        assert!(!is_quiescent(&state));
        let close = update(
            &mut state,
            Message::Completed {
                request: 17,
                result: Ok(()),
            },
        );
        let first = state.close_attempt.clone().unwrap();
        let mut outputs = iced_runtime::task::into_stream(close).expect("ordinary owned close");
        assert!(
            tokio::time::timeout(Duration::from_millis(10), outputs.next())
                .await
                .is_err()
        );
        assert!(!is_quiescent(&state));
        // Drop only releases the fixture's runner gate. The State-produced task
        // below, not SignalFixture::finish, must perform Engine::shutdown/join.
        drop(fixture);
        let iced_runtime::Action::Output(old @ Message::Closed { result: Ok(()), .. }) =
            tokio::time::timeout(Duration::from_secs(5), outputs.next())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("ordinary close must join the original engine");
        };
        assert!(outputs.next().await.is_none());
        // Inject a negative controller receipt to exercise retry, while retaining
        // the actual old success callback as the adversarial delayed message.
        drop(update(
            &mut state,
            Message::Closed {
                request: u64::MAX,
                attempt: first.clone(),
                result: Err("Injected close observer failure".into()),
            },
        ));
        assert!(state.engine.is_some() && !is_quiescent(&state));
        let retry = retry_shutdown(&mut state);
        let second = state.close_attempt.clone().unwrap();
        assert!(!first.same(&second));
        assert_eq!(update(&mut state, old).units(), 0);
        assert_eq!(
            update(
                &mut state,
                Message::Completed {
                    request: u64::MAX,
                    result: Ok(()),
                }
            )
            .units(),
            0
        );
        assert!(
            state
                .close_attempt
                .as_ref()
                .is_some_and(|owned| owned.same(&second))
        );
        assert!(state.pending == Some((u64::MAX, Job::Close)));
        assert!(state.engine.is_some() && !is_quiescent(&state));
        let mut outputs = iced_runtime::task::into_stream(retry).expect("ordinary owned retry");
        let iced_runtime::Action::Output(message @ Message::Closed { result: Ok(()), .. }) =
            tokio::time::timeout(Duration::from_secs(5), outputs.next())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("retry must read the original engine's joined receipt");
        };
        assert_eq!(update(&mut state, message).units(), 0);
        assert!(outputs.next().await.is_none());
        assert!(state.engine.is_none() && is_quiescent(&state));
        assert!(state.close_attempt.is_none());
        assert!(shutdown_error(&state).is_none());
        assert_eq!(state.sequence, u64::MAX);
    }

    #[tokio::test]
    async fn explicit_shutdown_retry_targets_only_retained_primary_and_orphan_owners() {
        let (primary, primary_fixture) = core::host_recovery_signal_fixture();
        let (orphan, orphan_fixture) = core::host_recovery_signal_fixture();
        let (unrelated, unrelated_fixture) = core::host_recovery_signal_fixture();
        let context = Context {
            account_id: "a".repeat(64),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-signal-fixture".into(),
            },
            config_dir: std::path::PathBuf::from("/unused-owned-signal-fixture"),
        };
        let mut state = State {
            desired: Some(context.clone()),
            current: Some(context),
            engine: Some(primary.clone()),
            ..State::default()
        };
        let automatic = set_context(&mut state, None);
        assert_eq!(automatic.units(), 1);
        drop(automatic); // No backend or clipboard task is polled by this fixture.
        assert!(primary_fixture.stop_requested());
        assert!(!primary_fixture.retry_requested());
        assert!(!orphan_fixture.retry_requested());
        let (request, Job::Close) = state.pending.unwrap() else {
            panic!("normal close expected");
        };
        let attempt = state.close_attempt.clone().unwrap();
        assert_eq!(
            update(
                &mut state,
                Message::Closed {
                    request,
                    attempt,
                    result: Err("Original cleanup remains recorded".into())
                }
            )
            .units(),
            0
        );
        assert!(state.needs_retry);
        state.orphans.insert(100, orphan.clone());
        let explicit = retry_shutdown(&mut state);
        assert_eq!(explicit.units(), 1);
        drop(explicit);
        assert!(primary_fixture.retry_requested());
        assert!(orphan_fixture.retry_requested());
        assert!(!unrelated_fixture.retry_requested());
        assert!(!unrelated_fixture.stop_requested());
        // These fixtures release and join their actual original runner tasks;
        // they do not supply native VPN resource or receipt evidence.
        primary_fixture.finish(&primary).await;
        orphan_fixture.finish(&orphan).await;
        unrelated_fixture.finish(&unrelated).await;
        let (request, Job::Close) = state.pending.unwrap() else {
            panic!("orphan close expected");
        };
        let attempt = state.close_attempt.clone().unwrap();
        let primary_close = update(
            &mut state,
            Message::OrphanClosed {
                request,
                attempt,
                result: Ok(()),
            },
        );
        assert_eq!(primary_close.units(), 1);
        drop(primary_close);
        let (request, Job::Close) = state.pending.unwrap() else {
            panic!("primary close expected");
        };
        let attempt = state.close_attempt.clone().unwrap();
        assert_eq!(
            update(
                &mut state,
                Message::Closed {
                    request,
                    attempt,
                    result: Ok(())
                }
            )
            .units(),
            0
        );
        assert!(is_quiescent(&state));
    }
}

#[cfg(test)]
pub(crate) fn populated_routing_render_fixture(hosting: bool) -> State {
    // Snapshot-only presentation: no Engine, account, route or permission is created.
    let mut state = setup_details_render_fixture();
    let exit = core::ExitIdentity {
        name: "Home gateway".into(),
        account_id: "ab".repeat(32),
        device_id: "cd".repeat(32),
    };
    let expires = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    state.snapshot = core::Snapshot {
        exits: vec![exit.clone()],
        ..core::Snapshot::default()
    };
    if hosting {
        state.snapshot.host = core::HostPhase::Active;
        state.snapshot.host_grant = Some(core::HostGrant {
            request: core::HostRequest {
                session_id: "owned-active-host-presentation".into(),
                account_id: "ef".repeat(32),
                device_id: "01".repeat(32),
            },
            access: core::Access::InternetAndPrivateNetworks,
            expires_at_unix_seconds: expires,
            dns_service: None,
        });
    } else {
        state.snapshot.client = core::ClientPhase::Connected;
        state.snapshot.selected_exit = Some(exit);
        state.snapshot.active_access = Some(core::Access::InternetOnly);
        state.snapshot.active_expires_at = Some(expires);
    }
    state
}

#[cfg(test)]
pub(crate) fn selected_host_status_render_fixture(
    availability: centeral_sdk::vpn::HostAvailability,
) -> State {
    // An unowned presentation snapshot: status never supplies an Engine or approval.
    let mut state = setup_details_render_fixture();
    let exit = core::ExitIdentity {
        name: "Home gateway".into(),
        account_id: "ab".repeat(32),
        device_id: "cd".repeat(32),
    };
    state.snapshot.exits = vec![exit.clone()];
    state.snapshot.can_connect = true;
    state.selected_exit = Some(exit.clone());
    state.snapshot.host_availability = Some((
        exit,
        centeral_sdk::vpn::HostAvailabilityObservation {
            generation: 7,
            availability,
            valid_for_millis: 2_000,
            system_dns: None,
        },
        std::time::Instant::now() + Duration::from_secs(2),
    ));
    state
}

#[cfg(test)]
pub(crate) fn setup_details_render_fixture() -> State {
    let context = Context {
        account_id: "ab".repeat(32),
        generation: 11,
        endpoint: centeral_sdk::Endpoint {
            port: 1,
            token: "unused-setup-presentation".into(),
        },
        config_dir: std::path::PathBuf::from("/unused/setup-presentation"),
    };
    State {
        desired: Some(context.clone()),
        current: Some(context),
        epoch: 11,
        snapshot: core::Snapshot {
            setup_issues: (1..=10)
                .map(|index| {
                    format!(
                        "Setup check {index}: routing support is unavailable in this owned fixture."
                    )
                })
                .collect(),
            setup_unverified: vec![
                "Resolver verification has not completed in this owned fixture.".into(),
            ],
            ..core::Snapshot::default()
        },
        ..State::default()
    }
}

#[cfg(test)]
mod setup_details_regression {
    use super::*;

    #[test]
    fn disclosure_stays_local_and_rejects_stale_revision_and_context() {
        let mut state = setup_details_render_fixture();
        let snapshot = state.snapshot.clone();
        let action = state.action(Action::ToggleSetupDetails);
        let semantic = SemanticTarget {
            context: state.desired.clone(),
            epoch: state.epoch,
            revision: state.revision,
            action: Action::ToggleSetupDetails,
        };
        assert!(resolve_semantic(&state, semantic.clone()).is_some());
        assert!(!action_enabled(&state, &Action::StartHosting));
        assert!(!action_enabled(&state, &Action::ReviewConnect));
        let focus = update(&mut state, action.clone());
        assert_eq!(focus.units(), 3);
        drop(focus);
        assert!(state.setup_details_open);
        assert_eq!(state.snapshot, snapshot);
        assert!(state.engine.is_none() && state.pending.is_none());
        assert_eq!(update(&mut state, action).units(), 0);
        assert!(state.setup_details_open);
        assert!(resolve_semantic(&state, semantic).is_none());

        state.pending = Some((7, Job::Command));
        let close = state.action(Action::ToggleSetupDetails);
        let focus = update(&mut state, close);
        assert_eq!(focus.units(), 1);
        drop(focus);
        assert!(!state.setup_details_open);
        assert!(state.pending == Some((7, Job::Command)));
        assert_eq!(state.snapshot, snapshot);

        let stale_context = SemanticTarget {
            context: state.desired.clone(),
            epoch: state.epoch,
            revision: state.revision,
            action: Action::ToggleSetupDetails,
        };
        state.desired.as_mut().unwrap().generation += 1;
        assert!(!action_enabled(&state, &Action::ToggleSetupDetails));
        assert!(resolve_semantic(&state, stale_context).is_none());
        state.pending = None;
        state.setup_details_open = true;
        drop(set_context(&mut state, None));
        assert!(!state.setup_details_open);
        assert!(!action_enabled(&state, &Action::ToggleSetupDetails));
        assert!(state.engine.is_none());
    }
}

#[cfg(test)]
pub(crate) fn discovery_render_fixture(
    engine: core::Engine,
    checked: Option<bool>,
    selected: bool,
) -> State {
    use std::sync::{Arc, atomic::AtomicBool};
    let mut state = setup_details_render_fixture();
    let account = &state.desired.as_ref().expect("fixture context").account_id;
    state.snapshot = core::discovery_render_snapshot(account, checked);
    state.engine = Some(engine);
    state.picker_visible = true;
    state.discovery = checked.map(|_| (1, Arc::new(AtomicBool::new(false))));
    state.selected_exit = selected.then(|| state.snapshot.exits[0].clone());
    state
}

#[cfg(test)]
pub(crate) use core::host_recovery_signal_fixture as discovery_render_owner_fixture;

#[cfg(test)]
pub(crate) fn host_routing_render_fixture(engine: core::Engine, listening: bool) -> State {
    let mut state = setup_details_render_fixture();
    state.engine = Some(engine);
    state.snapshot = core::Snapshot {
        can_host: true,
        ..core::Snapshot::default()
    };
    if listening {
        state.snapshot.host = core::HostPhase::Listening;
        state.snapshot.host_enable_ipv6 = Some(true);
        state.snapshot.requests.push(core::HostRequest {
            session_id: "owned-host-routing-request".into(),
            account_id: "ab".repeat(32),
            device_id: "cd".repeat(32),
        });
    }
    state
}

#[cfg(test)]
#[tokio::test]
async fn client_family_review_cannot_carry_ipv6_to_a_replacement_exit() {
    let (engine, owner) = discovery_render_owner_fixture();
    let mut state = discovery_render_fixture(engine.clone(), None, true);
    let open = state.action(Action::ReviewConnect);
    drop(update(&mut state, open));
    let opt_in = state.action(Action::SetClientIpv6(true));
    drop(update(&mut state, opt_in));
    assert!(matches!(
        state.review,
        Some(Review::Connect {
            require_ipv6: true,
            ..
        })
    ));

    let previous = state.selected_exit.clone().unwrap();
    let replacement = core::ExitIdentity {
        name: previous.name.clone(),
        account_id: previous.account_id.clone(),
        device_id: "ef".repeat(32),
    };
    state.apply_snapshot(core::Snapshot {
        exits: vec![replacement.clone()],
        can_connect: true,
        ..core::Snapshot::default()
    });
    assert!(!action_enabled(&state, &Action::ConfirmReview));
    assert!(!action_enabled(&state, &Action::SetClientIpv6(false)));
    let cancel = state.action(Action::CancelReview);
    drop(update(&mut state, cancel));
    // Selection is the completed picker choice for the new authenticated device.
    state.selected_exit = Some(replacement.clone());
    let open = state.action(Action::ReviewConnect);
    drop(update(&mut state, open));
    assert!(
        matches!(state.review, Some(Review::Connect { ref exit, require_ipv6: false, .. }) if exit == &replacement)
    );
    assert!(action_enabled(&state, &Action::ConfirmReview));
    drop(state);
    owner.finish(&engine).await;
}

#[cfg(test)]
#[tokio::test]
async fn system_dns_review_requires_the_same_live_offer_to_confirm() {
    use centeral_sdk::vpn::{HostAvailability, HostAvailabilityObservation, SystemDnsOffer};
    let (engine, owner) = discovery_render_owner_fixture();
    let mut state = discovery_render_fixture(engine.clone(), None, true);
    let exit = state.selected_exit.clone().unwrap();
    let expiry = std::time::Instant::now() + Duration::from_secs(2);
    let mut report = HostAvailabilityObservation {
        generation: 7,
        availability: HostAvailability::Accepting,
        valid_for_millis: 2_000,
        system_dns: Some(SystemDnsOffer {
            endpoint: "100.103.0.53".parse().unwrap(),
            revision: 17,
        }),
    };
    state.snapshot.local_device = Some("original-local-device".into());
    state.snapshot.host_availability = Some((exit.clone(), report.clone(), expiry));
    let open = state.action(Action::ReviewConnect);
    drop(update(&mut state, open));
    assert!(matches!(
        state.review,
        Some(Review::Connect {
            system_dns: Some(_),
            ..
        })
    ));
    assert!(action_enabled(&state, &Action::ConfirmReview));
    assert!(!action_enabled(&state, &Action::SetClientIpv6(true)));
    assert!(!action_enabled(&state, &Action::SetPrivate(true)));
    state.snapshot.host_availability = None;
    assert!(!action_enabled(&state, &Action::ConfirmReview));
    report.system_dns.as_mut().unwrap().revision += 1;
    state.snapshot.host_availability = Some((exit, report, expiry));
    assert!(!action_enabled(&state, &Action::ConfirmReview));
    drop(state);
    owner.finish(&engine).await;
}

#[cfg(test)]
#[tokio::test]
async fn host_review_requires_the_same_immutable_routing_choice() {
    let (engine, owner) = discovery_render_owner_fixture();
    let mut state = host_routing_render_fixture(engine.clone(), false);
    assert!(!state.host_ipv6_draft);
    let choose = state.action(Action::SetHostIpv6(true));
    assert_eq!(update(&mut state, choose).units(), 0);
    assert!(state.host_ipv6_draft);
    let start = state.action(Action::StartHosting);
    let work = update(&mut state, start);
    assert_eq!(work.units(), 1);
    assert!(state.host_ipv6_draft);
    assert!(!action_enabled(&state, &Action::SetHostIpv6(false)));
    assert!(action_enabled(&state, &Action::StopHosting));
    drop(work);
    let Some((request, Job::Command)) = state.pending else {
        panic!("expected pending start")
    };
    drop(update(
        &mut state,
        Message::Completed {
            request,
            result: Err("Owned start failure".into()),
        },
    ));
    assert_eq!(state.error.as_deref(), Some("Owned start failure"));
    assert!(
        state.host_ipv6_draft,
        "failed start must preserve the chosen routing families"
    );
    state.snapshot.can_host = true;
    let retry = state.action(Action::StartHosting);
    assert_eq!(update(&mut state, retry).units(), 1);
    assert!(state.host_ipv6_draft);

    state = host_routing_render_fixture(engine.clone(), true);
    let request = state.snapshot.requests[0].clone();
    let review = state.action(Action::ReviewHost(request.clone()));
    drop(update(&mut state, review));
    assert!(matches!(
        state.review,
        Some(Review::Host {
            enable_ipv6: true,
            ..
        })
    ));
    assert!(review_live(&state));
    state.snapshot.host_enable_ipv6 = Some(false);
    assert!(!action_enabled(&state, &Action::ConfirmReview));
    state.review = None;
    state.snapshot.host_enable_ipv6 = None;
    assert!(!action_enabled(
        &state,
        &Action::ReviewHost(request.clone())
    ));
    assert!(action_enabled(&state, &Action::Reject(request)));
    state.snapshot.host_enable_ipv6 = Some(true);
    state.host_ipv6_draft = true;
    state.apply_snapshot(core::Snapshot {
        host_stops_completed: 1,
        ..core::Snapshot::default()
    });
    assert!(
        !state.host_ipv6_draft,
        "confirmed stop resets the next start to IPv4"
    );
    state.host_ipv6_draft = true;
    drop(set_context(&mut state, None));
    assert!(
        !state.host_ipv6_draft,
        "a replacement owner gets the default"
    );
    drop(state);
    owner.finish(&engine).await;
}
