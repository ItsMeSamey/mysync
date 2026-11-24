//! Explicit read-only native device comparison, scoped to one current attachment.
use super::*;
use centeral::service::NativeReportLifetime;
use centeral_sdk::folder_run::NativeFolderBinding;
use centeral_sdk::native_folder_session::{
    NativeFolderActionCheck, NativeFolderPeerTarget as PeerManagedRunTarget,
};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Devices(SyncSet),
    Check(SyncSet, PeerManagedRunTarget),
}
impl Action {
    fn set(&self) -> &SyncSet {
        match self {
            Self::Devices(set) | Self::Check(set, _) => set,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityDisclosure {
    pub(super) set: SyncSet,
    account: String,
    generation: u64,
    revision: u64,
    show: bool,
}
#[derive(Clone, Debug)]
pub(crate) enum QueryMessage {
    Identities(IdentityDisclosure),
    Action(Action),
    Refresh(u64, Action),
    Finished(Box<QueryTicket>, QueryResult),
    ObservationRetired(Box<QueryTicket>, bool),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueryTicket {
    sequence: u64,
    context: Context,
    binding: NativeFolderBinding,
    action: Action,
}
#[derive(Clone, Debug)]
pub(crate) enum QueryResult {
    Devices(Vec<PeerManagedRunTarget>),
    Compared {
        check: Box<NativeFolderActionCheck>,
        received: Instant,
        lifetime: Option<NativeReportLifetime>,
    },
    Unavailable,
    SessionClosed,
}
impl QueryResult {
    fn is_live(&self) -> bool {
        match self {
            Self::Compared { lifetime, .. } => lifetime
                .as_ref()
                .map_or(cfg!(test), NativeReportLifetime::is_live),
            _ => true,
        }
    }
}
struct ObservedDevice {
    ticket: QueryTicket,
    target: PeerManagedRunTarget,
    status: completed_views::SampledStatus,
    lifetime: Option<NativeReportLifetime>,
}
impl ObservedDevice {
    fn is_live(&self) -> bool {
        self.lifetime
            .as_ref()
            .map_or(cfg!(test), NativeReportLifetime::is_live)
    }
}
struct Interest {
    context: Context,
    set: SyncSet,
    binding: NativeFolderBinding,
    // Only targets the user explicitly checked; rediscovery never opts in a new generation.
    peers: std::collections::VecDeque<PeerManagedRunTarget>,
}

#[derive(Default)]
pub(super) struct Queries {
    pub revision: u64,
    interest: Option<Interest>,
    refresh_due: bool,
    checks_remaining: usize,
    automatic: bool,
    manual_next: Option<QueryTicket>,
    pending: Option<(QueryTicket, tokio::sync::watch::Sender<bool>)>,
    shown: Option<(QueryTicket, QueryResult)>,
    observations: Vec<ObservedDevice>,
    observation_binding: Option<NativeFolderBinding>,
    #[cfg(test)]
    render_binding: Option<NativeFolderBinding>,
    devices: Option<(Context, SyncSet, Vec<PeerManagedRunTarget>, bool)>,
}
impl Queries {
    pub(super) fn pause_for_sync(&mut self) {
        self.refresh_due = false;
        self.checks_remaining = 0;
        self.revision = self.revision.saturating_add(1);
        if self.automatic
            && let Some((_, cancel)) = &self.pending
        {
            cancel.send_replace(true);
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.pause_for_sync();
        if let Some((_, cancel)) = &self.pending {
            cancel.send_replace(true);
        }
        self.interest = None;
        self.manual_next = None;
        self.clear_observations();
        self.shown = None;
        self.devices = None;
    }
    fn shown_current(&self) -> Option<&(QueryTicket, QueryResult)> {
        self.shown.as_ref().filter(|(_, result)| result.is_live())
    }
    fn clear_observations(&mut self) {
        self.observations.clear();
        self.observation_binding = None;
    }
    fn listed(&self, context: &Context, set: &SyncSet) -> Option<&[PeerManagedRunTarget]> {
        let (owner, expected, devices, _) = self.devices.as_ref()?;
        (owner == context && expected == set).then_some(devices.as_slice())
    }
    fn display_list(
        &self,
        context: &Context,
        set: &SyncSet,
        binding: Option<&NativeFolderBinding>,
    ) -> Option<&(Context, SyncSet, Vec<PeerManagedRunTarget>, bool)> {
        let list = self.devices.as_ref()?;
        if &list.0 != context {
            return None;
        }
        match &self.interest {
            Some(interest) => (binding == Some(&interest.binding)
                && &interest.context == context
                && list.1.same_sharing_configuration(set))
            .then_some(list),
            None => (list.1 == *set).then_some(list),
        }
    }
    fn rebound_manual(
        &self,
        request: QueryTicket,
        set: &SyncSet,
        binding: Option<&NativeFolderBinding>,
    ) -> Option<Action> {
        if binding != Some(&request.binding)
            || !request.action.set().same_sharing_configuration(set)
        {
            return None;
        }
        match request.action {
            Action::Devices(_) => Some(Action::Devices(set.clone())),
            Action::Check(_, target)
                if self
                    .listed(&request.context, set)?
                    .iter()
                    .filter(|peer| **peer == target)
                    .count()
                    == 1 =>
            {
                Some(Action::Check(set.clone(), target))
            }
            _ => None,
        }
    }
    fn start(&mut self, ticket: QueryTicket, cancel: tokio::sync::watch::Sender<bool>) {
        if self.observation_binding.as_ref() != Some(&ticket.binding) {
            self.clear_observations();
        }
        if !self.automatic {
            self.checks_remaining = 0;
            let current = self.interest.as_ref().is_some_and(|interest| {
                interest.context == ticket.context
                    && interest.binding == ticket.binding
                    && interest.set.same_sharing_configuration(ticket.action.set())
            });
            if !current {
                self.interest = Some(Interest {
                    context: ticket.context.clone(),
                    set: ticket.action.set().clone(),
                    binding: ticket.binding.clone(),
                    peers: Default::default(),
                });
            }
            if let Action::Check(_, target) = &ticket.action
                && let Some(interest) = &mut self.interest
                && !interest.peers.contains(target)
            {
                interest.peers.push_back(target.clone());
            }
        }
        match &ticket.action {
            Action::Devices(_) if self.automatic => {}
            Action::Devices(_) => {
                self.clear_observations();
                self.devices = None;
            }
            Action::Check(_, target) if !self.automatic => {
                self.observations.retain(|peer| &peer.target != target)
            }
            Action::Check(_, _) => {}
        }
        self.pending = Some((ticket, cancel));
        self.shown = None;
    }
    #[cfg(test)]
    fn status(&self, context: &Context, set: &SyncSet) -> Option<completed_views::Presentation> {
        self.status_with_label(context, set, |target| {
            format!("Device {}", short_id(&target.device_id))
        })
    }
    fn status_with_label(
        &self,
        context: &Context,
        set: &SyncSet,
        label: impl Fn(&PeerManagedRunTarget) -> String,
    ) -> Option<completed_views::Presentation> {
        let current =
            |ticket: &QueryTicket| &ticket.context == context && ticket.action.set() == set;
        if let Some((ticket, _)) = &self.pending
            && current(ticket)
        {
            let (headline, details) = match &ticket.action {
                Action::Devices(_) => ("Finding connected devices…", Vec::new()),
                Action::Check(_, target) => ("Checking device…", vec![label(target)]),
            };
            return Some(completed_views::Presentation {
                headline,
                details,
                sample: None,
                running_receipt_age: None,
            });
        }
        let (ticket, result) = self.shown_current()?;
        if !current(ticket) {
            return None;
        }
        match result {
            QueryResult::Devices(_) => None,
            QueryResult::Compared {
                check, received, ..
            } => Some(completed_views::native_presentation(
                &check.report,
                check.action_counts,
                *received,
                Instant::now(),
                &label(&check.report.target),
            )),
            QueryResult::SessionClosed => Some(completed_views::Presentation {
                headline: "Device reporting session closed",
                details: Vec::new(),
                sample: None,
                running_receipt_age: None,
            }),
            QueryResult::Unavailable => Some(match &ticket.action {
                Action::Devices(_) => completed_views::Presentation {
                    headline: "Device list unavailable",
                    details: Vec::new(),
                    sample: None,
                    running_receipt_age: None,
                },
                Action::Check(_, target) => completed_views::Presentation {
                    headline: "Device check unavailable",
                    details: vec![label(target)],
                    sample: None,
                    running_receipt_age: None,
                },
            }),
        }
    }
    fn finish_for_binding(
        &mut self,
        ticket: QueryTicket,
        result: QueryResult,
        transport: Option<(&NativeFolderBinding, bool)>,
    ) {
        if transport == Some((&ticket.binding, false)) {
            self.finish(ticket, result);
        } else {
            self.clear_observations();
            if self.listed(&ticket.context, ticket.action.set()).is_some() {
                self.devices = None;
            }
            self.interest = None;
            self.manual_next = None;
            if transport == Some((&ticket.binding, true)) {
                self.shown = Some((ticket, QueryResult::SessionClosed));
                self.revision = self.revision.saturating_add(1);
            }
        }
    }
    fn finish(&mut self, ticket: QueryTicket, result: QueryResult) {
        let result = match (&ticket.action, result) {
            (Action::Devices(set), QueryResult::Devices(devices)) => {
                let show_ids =
                    self.automatic && self.devices.as_ref().is_some_and(|(_, _, _, show)| *show);
                if let Some(interest) = &mut self.interest {
                    interest.peers.retain(|peer| devices.contains(peer));
                }
                self.observations
                    .retain(|peer| devices.contains(&peer.target) && peer.is_live());
                self.devices = Some((
                    ticket.context.clone(),
                    set.clone(),
                    devices.clone(),
                    show_ids,
                ));
                QueryResult::Devices(devices)
            }
            (Action::Check(_, target), compared @ QueryResult::Compared { .. })
                if compared.is_live() =>
            {
                match &compared {
                    QueryResult::Compared { check, .. }
                        if check.report.target == *target
                            && check.report.attachment_incarnation
                                == ticket.binding.attachment_incarnation
                            && check.report.bundle == ticket.binding.bundle =>
                    {
                        compared
                    }
                    _ => QueryResult::Unavailable,
                }
            }
            (Action::Devices(_), _) => {
                self.devices = None;
                self.clear_observations();
                QueryResult::Unavailable
            }
            _ => QueryResult::Unavailable,
        };
        if let Action::Check(_, target) = &ticket.action {
            self.observations.retain(|peer| &peer.target != target);
        }
        if let (
            Action::Check(set, target),
            QueryResult::Compared {
                check,
                received,
                lifetime,
            },
        ) = (&ticket.action, &result)
            && self
                .listed(&ticket.context, set)
                .is_some_and(|devices| devices.iter().filter(|peer| *peer == target).count() == 1)
            && let Some(status) = completed_views::SampledStatus::from_check(check, *received)
        {
            self.observation_binding = Some(ticket.binding.clone());
            self.observations.push(ObservedDevice {
                ticket: ticket.clone(),
                target: target.clone(),
                status,
                lifetime: lifetime.clone(),
            });
        }
        self.shown = Some((ticket, result));
        self.revision = self.revision.saturating_add(1);
    }
    pub(super) fn joined(&self) -> bool {
        self.pending.is_none()
    }
    fn admits_explicit_action(&self) -> bool {
        self.pending.as_ref().is_none_or(|(ticket, cancel)| {
            self.automatic
                && !*cancel.borrow()
                && ticket.sequence == self.revision
                && self.manual_next.is_none()
        })
    }
}
fn visible_folder<'a>(
    state: &'a State,
    owner: &Context,
    expected: &SyncSet,
) -> Option<&'a SyncSet> {
    if state.context.as_ref() != Some(owner)
        || !no_form(state)
        || !state.expanded_folder_details.contains(&expected.id)
    {
        return None;
    }
    let snapshot = state.snapshot.as_ref()?;
    let mut matching = snapshot.sets.iter().filter(|set| set.id == expected.id);
    let set = matching.next()?;
    if matching.next().is_some()
        || !set.same_sharing_configuration(expected)
        || !inspector_action_visible(state, &set.id)
    {
        return None;
    }
    Some(set)
}

pub(super) fn retire_hidden(state: &mut State) {
    if state
        .completed_queries
        .interest
        .as_ref()
        .is_some_and(|interest| visible_folder(state, &interest.context, &interest.set).is_none())
    {
        state.completed_queries.invalidate();
    }
}

pub(super) fn after_sync(state: &mut State) -> Task<Message> {
    let Some(interest) = &state.completed_queries.interest else {
        return Task::none();
    };
    let folder = visible_folder(state, &interest.context, &interest.set).cloned();
    let Some(set) = folder else {
        state.completed_queries.invalidate();
        return Task::none();
    };
    if !state.completed_queries.joined() {
        state.completed_queries.refresh_due = true;
        return Task::none();
    }
    state.completed_queries.refresh_due = false;
    Task::done(Message::CompletedViews(QueryMessage::Refresh(
        state.completed_queries.revision,
        Action::Devices(set),
    )))
}

pub(super) fn identities_current(state: &State, disclosure: &IdentityDisclosure) -> bool {
    let Some((owner, set, devices, shown)) = &state.completed_queries.devices else {
        return false;
    };
    state.context.as_ref() == Some(owner)
        && owner.account_id == disclosure.account
        && owner.generation == disclosure.generation
        && set == &disclosure.set
        && !devices.is_empty()
        && *shown != disclosure.show
        && state.completed_queries.revision == disclosure.revision
        && eligible(state, set)
        && folder_disclosure_allowed(state, set)
        && state.expanded_folder_details.contains(&set.id)
}

pub(super) fn action_current(state: &State, action: &Action) -> bool {
    let set = action.set();
    let Some(context) = &state.context else {
        return false;
    };
    if state.pending.is_some()
        || !state.completed_queries.admits_explicit_action()
        || !eligible(state, set)
        || !folder_disclosure_current(state, set)
        || !state.expanded_folder_details.contains(&set.id)
        || state.native_runs.binding(context, set).is_none()
    {
        return false;
    }
    match action {
        Action::Devices(_) => true,
        Action::Check(_, target) => {
            state
                .completed_queries
                .listed(context, set)
                .is_some_and(|devices| {
                    devices
                        .iter()
                        .filter(|candidate| *candidate == target)
                        .count()
                        == 1
                })
        }
    }
}
fn start_query(state: &mut State, action: Action, automatic: bool) -> Task<Message> {
    if !state.completed_queries.joined() || !action_current(state, &action) {
        return Task::none();
    }
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    let Some((session, binding)) = state.native_runs.session(&context, action.set()) else {
        return Task::none();
    };
    if automatic
        && state
            .completed_queries
            .interest
            .as_ref()
            .is_none_or(|interest| binding != interest.binding)
    {
        state.completed_queries.invalidate();
        return Task::none();
    }
    state.completed_queries.revision = state.completed_queries.revision.saturating_add(1);
    let ticket = QueryTicket {
        sequence: state.completed_queries.revision,
        context,
        binding,
        action,
    };
    let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
    state.completed_queries.automatic = automatic;
    state.completed_queries.start(ticket.clone(), cancel);
    let owners = state.native_runs.clone();
    Task::perform(
        async move {
            let stopped = cancelled.clone();
            let observe = async {
                if *stopped.borrow()
                    || owners
                        .binding(&ticket.context, ticket.action.set())
                        .as_ref()
                        != Some(&ticket.binding)
                {
                    return QueryResult::Unavailable;
                }
                let result = match &ticket.action {
                    Action::Devices(_) => {
                        let Ok(mut transport) =
                            tokio::time::timeout(Duration::from_secs(10), session.transport.lock())
                                .await
                        else {
                            return QueryResult::Unavailable;
                        };
                        if *stopped.borrow() {
                            return QueryResult::Unavailable;
                        }
                        match transport
                            .targets(&ticket.binding.attachment_incarnation)
                            .await
                        {
                            Ok(devices) => {
                                let mut seen = std::collections::BTreeSet::new();
                                if devices.iter().any(|device| {
                                    !seen.insert((
                                        device.account_public_key.clone(),
                                        device.device_id.clone(),
                                        device.generation,
                                    ))
                                }) {
                                    QueryResult::Unavailable
                                } else {
                                    QueryResult::Devices(devices)
                                }
                            }
                            Err(_) => QueryResult::Unavailable,
                        }
                    }
                    Action::Check(_, target) => {
                        let Some(controller) = owners.controller(&ticket.context) else {
                            return QueryResult::Unavailable;
                        };
                        let Some(lifetime) = controller
                            .observe_native_folder_report(&ticket.binding, target)
                            .await
                        else {
                            return QueryResult::Unavailable;
                        };
                        let Ok(mut transport) =
                            tokio::time::timeout(Duration::from_secs(10), session.transport.lock())
                                .await
                        else {
                            return QueryResult::Unavailable;
                        };
                        if *stopped.borrow() {
                            return QueryResult::Unavailable;
                        }
                        match transport
                            .check_with_actions(
                                &ticket.binding.attachment_incarnation,
                                target.clone(),
                            )
                            .await
                        {
                            Ok(report) if lifetime.is_live() => QueryResult::Compared {
                                check: Box::new(report),
                                received: Instant::now(),
                                lifetime: Some(lifetime),
                            },
                            _ => QueryResult::Unavailable,
                        }
                    }
                };
                if owners
                    .binding(&ticket.context, ticket.action.set())
                    .as_ref()
                    != Some(&ticket.binding)
                {
                    return QueryResult::Unavailable;
                }
                result
            };
            // Dropping an issued native exchange aborts the shared folder transport.
            // Background reads drain under its existing deadline; stale tickets cannot publish.
            let result = if automatic {
                observe.await
            } else {
                tokio::select! { biased;
                    _ = async { if !*cancelled.borrow() { let _ = cancelled.changed().await; } } => QueryResult::Unavailable,
                    result = tokio::time::timeout(Duration::from_secs(10), observe) => result.unwrap_or(QueryResult::Unavailable),
                }
            };
            Message::CompletedViews(QueryMessage::Finished(Box::new(ticket), result))
        },
        |message| message,
    )
}
pub(super) fn update(state: &mut State, message: QueryMessage) -> Task<Message> {
    match message {
        QueryMessage::Refresh(revision, action) => {
            if revision != state.completed_queries.revision || state.pending.is_some() {
                return Task::none();
            }
            let Some(interest) = &state.completed_queries.interest else {
                return Task::none();
            };
            if visible_folder(state, &interest.context, &interest.set) != Some(action.set())
                || state
                    .native_runs
                    .binding(&interest.context, action.set())
                    .as_ref()
                    != Some(&interest.binding)
            {
                state.completed_queries.invalidate();
                return Task::none();
            }
            start_query(state, action, true)
        }
        QueryMessage::ObservationRetired(ticket, retired) => {
            if retired {
                state
                    .completed_queries
                    .observations
                    .retain(|sample| sample.ticket != *ticket);
                if state
                    .completed_queries
                    .shown
                    .as_ref()
                    .is_some_and(|(shown, _)| *shown == *ticket)
                {
                    state.completed_queries.shown = None;
                }
            }
            Task::none()
        }
        QueryMessage::Identities(disclosure) => {
            if identities_current(state, &disclosure)
                && let Some((_, _, _, shown)) = &mut state.completed_queries.devices
            {
                *shown = disclosure.show;
            }
            Task::none()
        }
        QueryMessage::Action(action) => {
            if !action_current(state, &action) {
                return Task::none();
            }
            if !state.completed_queries.joined() {
                // Let an admitted serial exchange finish before the explicit action.
                let Some(context) = state.context.clone() else {
                    return Task::none();
                };
                if let Some(binding) = state.native_runs.binding(&context, action.set()) {
                    state.completed_queries.manual_next = Some(QueryTicket {
                        sequence: state.completed_queries.revision,
                        context,
                        binding,
                        action,
                    });
                }
                return Task::none();
            }
            start_query(state, action, false)
        }
        QueryMessage::Finished(ticket, result) => {
            let ticket = *ticket;
            if state
                .completed_queries
                .pending
                .as_ref()
                .map(|(pending, _)| pending)
                != Some(&ticket)
            {
                return Task::none();
            }
            state.completed_queries.pending = None;
            let automatic = state.completed_queries.automatic;
            if ticket.sequence != state.completed_queries.revision
                || !state
                    .expanded_folder_details
                    .contains(&ticket.action.set().id)
                || state.context.as_ref() != Some(&ticket.context)
                || state.pending.is_some()
                || !folder_disclosure_current(state, ticket.action.set())
            {
                state.completed_queries.automatic = false;
                if state.completed_queries.refresh_due && state.pending.is_none() {
                    return after_sync(state);
                }
                return Task::none();
            }
            let retained = state
                .native_runs
                .retained_binding(&ticket.context, ticket.action.set());
            let transport = retained
                .as_ref()
                .map(|(binding, abort)| (binding, abort.is_closed()));
            settle(state, ticket, result, transport, automatic)
        }
    }
}
fn settle(
    state: &mut State,
    ticket: QueryTicket,
    result: QueryResult,
    transport: Option<(&NativeFolderBinding, bool)>,
    automatic: bool,
) -> Task<Message> {
    state
        .completed_queries
        .finish_for_binding(ticket.clone(), result, transport);
    state.completed_queries.automatic = false;
    let retirement = match state.completed_queries.shown_current() {
        Some((
            _,
            QueryResult::Compared {
                lifetime: Some(lifetime),
                ..
            },
        )) => {
            let observed = ticket.clone();
            Task::perform(lifetime.retirement(), move |retired| {
                Message::CompletedViews(QueryMessage::ObservationRetired(
                    Box::new(observed.clone()),
                    retired,
                ))
            })
        }
        _ => Task::none(),
    };
    if let Some(request) = state.completed_queries.manual_next.take()
        && let Some(set) = visible_folder(state, &request.context, request.action.set())
        && let Some(action) = state.completed_queries.rebound_manual(
            request.clone(),
            set,
            state.native_runs.binding(&request.context, set).as_ref(),
        )
        && action_current(state, &action)
    {
        return Task::batch([retirement, start_query(state, action, false)]);
    }
    if automatic && let Some(interest) = &mut state.completed_queries.interest {
        if matches!(ticket.action, Action::Devices(_)) {
            state.completed_queries.checks_remaining = if state.completed_queries.devices.is_some()
            {
                interest.peers.len()
            } else {
                0
            };
        }
        if state.completed_queries.checks_remaining > 0
            && let Some(target) = interest.peers.pop_front()
        {
            state.completed_queries.checks_remaining -= 1;
            // Resume from the next peer if explicit work interrupts this round.
            interest.peers.push_back(target.clone());
            let next = Action::Check(ticket.action.set().clone(), target);
            let schedule = Task::done(Message::CompletedViews(QueryMessage::Refresh(
                state.completed_queries.revision,
                next,
            )));
            return Task::batch([retirement, schedule]);
        }
    }
    retirement
}

pub(super) fn observed_connections(
    state: &mut State,
    context: &Context,
    records: &[centeral_sdk::protocol::ConnectionMetricRecord],
    started: Instant,
) {
    if state.context.as_ref() != Some(context) {
        return;
    }
    let retired_target = |target: &PeerManagedRunTarget, received| {
        let mut current = records.iter().filter(|record| {
            record.account_public_key == target.account_public_key
                && record.device_id == target.device_id
        });
        let exact = current
            .next()
            .is_some_and(|record| record.generation == target.generation)
            && current.next().is_none();
        started >= received && !exact
    };
    state
        .completed_queries
        .observations
        .retain(|sample| !retired_target(&sample.target, sample.status.received()));
    let retired = state
        .completed_queries
        .shown
        .as_ref()
        .is_some_and(|(ticket, result)| {
            let QueryResult::Compared {
                check, received, ..
            } = result
            else {
                return false;
            };
            ticket.context == *context && retired_target(&check.report.target, *received)
        });
    // Connection metrics retire this presentation only. Other sampled peers
    // and a current in-flight check keep their original owners.
    if retired {
        state.completed_queries.shown = None;
    }
}

fn short_id(value: &str) -> String {
    if value.is_ascii() {
        crate::app::short_key(value)
    } else {
        value.to_owned()
    }
}

fn display_name(value: &str) -> Option<&str> {
    let name = value.trim();
    (!name.is_empty() && name.len() <= 256 && !value.chars().any(|c| c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))).then_some(name)
}

fn peer_name(
    snapshot: Option<&centeral::service::UiSnapshot>,
    target: &PeerManagedRunTarget,
) -> Option<String> {
    let snapshot = snapshot?;
    if snapshot.local_public_key == target.account_public_key {
        let mut rows = snapshot
            .devices
            .iter()
            .filter(|row| row.id == target.device_id);
        let row = rows.next()?;
        if rows.next().is_some() || row.current || row.revoked {
            return None;
        }
        display_name(&row.name).map(str::to_owned)
    } else {
        let person = crate::app::unique_person(snapshot, &target.account_public_key)?;
        if person.status != centeral_sdk::protocol::ConnectionStatus::Connected {
            return None;
        }
        display_name(person.display_name.as_deref()?).map(|name| format!("{name}’s device"))
    }
}

fn check_control(set: &SyncSet, target: &PeerManagedRunTarget) -> String {
    format!(
        "completed-check:{}:{}:{}:{}",
        set.id, target.account_public_key, target.device_id, target.generation
    )
}

fn full_identity(target: &PeerManagedRunTarget) -> String {
    format!(
        "Account: {}\nDevice: {}",
        wrapped_id(&target.account_public_key),
        wrapped_id(&target.device_id)
    )
}

fn peer_labels(
    snapshot: Option<&centeral::service::UiSnapshot>,
    targets: &[PeerManagedRunTarget],
) -> Vec<String> {
    use std::collections::BTreeMap;
    let mut devices = BTreeMap::new();
    let mut pairs = BTreeMap::new();
    let fingerprints: Vec<_> = targets
        .iter()
        .map(|target| {
            let device = short_id(&target.device_id);
            let account = short_id(&target.account_public_key);
            *devices.entry(device.clone()).or_insert(0usize) += 1;
            *pairs
                .entry((device.clone(), account.clone()))
                .or_insert(0usize) += 1;
            (device, account)
        })
        .collect();
    targets
        .iter()
        .zip(fingerprints)
        .map(|(target, pair)| {
            let (device, account) = &pair;
            let name = peer_name(snapshot, target);
            if targets.len() == 1 {
                return name.unwrap_or_else(|| format!("Device {device}"));
            }
            // A fingerprint stays visible on every choice even if different saved names look alike.
            let detail = if pairs[&pair] > 1 {
                full_identity(target)
            } else if devices[device] > 1 {
                format!("Device {device} · Account {account}")
            } else {
                format!("Device {device}")
            };
            match name {
                Some(name) => format!("{name}\n{detail}"),
                None => detail,
            }
        })
        .collect()
}

// Share the width breakpoint with the peer choice grid below.
const SINGLE_COLUMN_MAX: f32 = 680.0;
const GAP: f32 = 8.0;

pub(super) fn view<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    set: &'a SyncSet,
    directory: Option<&centeral::service::UiSnapshot>,
) -> Element<'a, Message> {
    let binding = state
        .context
        .as_ref()
        .filter(|_| eligible(state, set) && folder_disclosure_current(state, set))
        .and_then(|context| state.native_runs.binding(context, set));
    #[cfg(test)]
    let binding = binding.or_else(|| state.completed_queries.render_binding.clone());
    let queries = &state.completed_queries;
    let display = state
        .context
        .as_ref()
        .and_then(|context| queries.display_list(context, set, binding.as_ref()));
    let listed = display
        .map(|(_, _, devices, _)| devices.as_slice())
        .unwrap_or_default();
    let labels = peer_labels(directory, listed);
    let disclosure = display.and_then(|(context, _, devices, shown)| {
        (!devices.is_empty()).then(|| IdentityDisclosure {
            set: set.clone(),
            account: context.account_id.clone(),
            generation: context.generation,
            revision: state.completed_queries.revision,
            show: !shown,
        })
    });
    let toolbar = responsive(move |size| {
        let action = Action::Devices(set.clone());
        let heading = text("Sync status on devices").size(14);
        let choose = control(
            state,
            owner,
            &format!("completed-devices:{}", set.id),
            "Choose device",
            action_current(state, &action),
            Message::CompletedViews(QueryMessage::Action(action)),
        );
        let identities = disclosure.as_ref().map(|disclosure| {
            control(
                state,
                owner,
                &format!("completed-identities:{}", set.id),
                if disclosure.show {
                    "Show device identities"
                } else {
                    "Hide device identities"
                },
                identities_current(state, disclosure),
                Message::CompletedViews(QueryMessage::Identities(disclosure.clone())),
            )
        });
        if size.width > SINGLE_COLUMN_MAX {
            row![
                heading,
                choose,
                identities.unwrap_or_else(|| iced::widget::Space::new().into())
            ]
            .spacing(GAP)
            .align_y(iced::alignment::Vertical::Center)
            .into()
        } else if size.width >= 520.0 {
            let status = row![heading, choose]
                .spacing(GAP)
                .align_y(iced::alignment::Vertical::Center);
            let mut toolbar = iced::widget::column![status]
                .spacing(GAP)
                .width(Length::Fill);
            if let Some(identities) = identities {
                toolbar = toolbar.push(identities);
            }
            toolbar.into()
        } else {
            let mut stacked = iced::widget::column![heading, choose]
                .spacing(GAP)
                .width(Length::Fill);
            if let Some(identities) = identities {
                stacked = stacked.push(identities);
            }
            stacked.into()
        }
    })
    .height(Length::Shrink);
    let mut body = iced::widget::column![toolbar]
        .spacing(GAP)
        .width(Length::Fill);
    let observations =
        if binding.as_ref() == queries.observation_binding.as_ref() && binding.is_some() {
            queries.observations.as_slice()
        } else {
            &[]
        };
    let latest_report = queries
        .shown_current()
        .and_then(|(_, result)| match result {
            QueryResult::Compared { check, .. } => Some(&check.report.target),
            _ => None,
        });
    let now = Instant::now();
    let status_target = queries
        .pending
        .as_ref()
        .and_then(|(ticket, _)| match &ticket.action {
            Action::Check(expected, target)
                if expected == set && state.context.as_ref() == Some(&ticket.context) =>
            {
                Some(target)
            }
            _ => None,
        })
        .or_else(|| {
            queries
                .shown
                .as_ref()
                .and_then(|(ticket, result)| match (&ticket.action, result) {
                    (Action::Check(expected, target), QueryResult::Unavailable)
                        if expected == set && state.context.as_ref() == Some(&ticket.context) =>
                    {
                        Some(target)
                    }
                    _ => None,
                })
        });
    let status_set = if queries.pending.is_some() {
        set
    } else {
        display.map_or(set, |(_, observed, _, _)| observed)
    };
    let mut status = state.context.as_ref().and_then(|context| {
        state
            .completed_queries
            .status_with_label(context, status_set, |target| {
                listed
                    .iter()
                    .zip(&labels)
                    .find(|(candidate, _)| *candidate == target)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| {
                        peer_name(directory, target)
                            .unwrap_or_else(|| format!("Device {}", short_id(&target.device_id)))
                    })
            })
    });
    if let Some((_, _, devices, shown)) = display {
        // Grid lays out against its own inner width, including inside the split inspector.
        // At 681 px two cells have over 336 px each. The cap keeps even very wide panes at two.
        let mut choices = iced::widget::Grid::new()
            .fluid(SINGLE_COLUMN_MAX)
            .spacing(GAP)
            .height(Length::Shrink);
        for (device, label) in devices.iter().zip(&labels) {
            let action = Action::Check(set.clone(), device.clone());
            let id = check_control(set, device);
            let check = control(
                state,
                owner,
                &id,
                &format!("Check {label}"),
                action_current(state, &action),
                Message::CompletedViews(QueryMessage::Action(action)),
            );
            let mut cell = iced::widget::column![check]
                .spacing(GAP)
                .width(Length::Fill);
            if status_target == Some(device)
                && let Some(progress) = status.take()
            {
                cell = cell.push(completed_views::view(progress, 12));
            }
            if (devices.len() > 1 || latest_report != Some(device))
                && let Some(observation) = observations
                    .iter()
                    .find(|sample| &sample.target == device && sample.is_live())
            {
                cell = cell.push(observation.status.view(now));
            }
            if *shown {
                let full = full_identity(device);
                if !label.contains(&full) {
                    cell = cell.push(semantic_adapter::readable(
                        state,
                        &format!("{id}-public"),
                        full.clone(),
                        false,
                        text(full)
                            .size(12)
                            .width(Length::Fill)
                            .wrapping(text::Wrapping::WordOrGlyph),
                    ));
                }
            }
            choices = choices.push(cell);
        }
        if !devices.is_empty() {
            body = body.push(container(choices).max_width(SINGLE_COLUMN_MAX * 2.0 + GAP));
        }
        if devices.is_empty() {
            body = body.push(text("No connected device is currently available to check.").size(12));
        }
    }
    if let Some(status) = status {
        body = body.push(completed_views::view(status, 12));
    }
    body.into()
}

#[cfg(test)]
pub(super) fn seed_running_render_fixture(
    state: &mut State,
    set: SyncSet,
    report: centeral_sdk::native_folder_session::NativeCompletedCheck,
) {
    assert_eq!(report.bundle.set_id(), set.id);
    let context = state.context.clone().unwrap();
    let binding = NativeFolderBinding {
        account_public_key: context.account_id.clone(),
        provider_instance: "presentation fixture".into(),
        attachment_incarnation: report.attachment_incarnation.clone(),
        bundle: report.bundle.clone(),
        mode: report.local.as_ref().unwrap().mode,
    };
    let ticket = QueryTicket {
        sequence: 0,
        context,
        binding,
        action: Action::Check(set, report.target.clone()),
    };
    state.completed_queries.shown = Some((
        ticket,
        QueryResult::Compared {
            check: Box::new(NativeFolderActionCheck {
                report,
                action_counts: None,
            }),
            received: Instant::now(),
            lifetime: None,
        },
    ));
}

#[cfg(test)]
#[test]
fn device_query_feedback_and_retry_follow_the_original_folder() {
    let mut state = super::tests::ready();
    let context = state.context.clone().unwrap();
    let folder = state.snapshot.as_ref().unwrap().sets[0].clone();
    let mut other = folder.clone();
    other.id = "e".repeat(32);
    let mut other_context = context.clone();
    other_context.generation += 1;
    let report = completed_views::running_check_fixture();
    let target = report.target.clone();
    let binding = NativeFolderBinding {
        account_public_key: context.account_id.clone(),
        provider_instance: "fixture".into(),
        attachment_incarnation: report.attachment_incarnation.clone(),
        bundle: report.bundle.clone(),
        mode: report.local.as_ref().unwrap().mode,
    };
    state.expanded_folder_details.insert(folder.id.clone());
    let ticket = |action| QueryTicket {
        sequence: 1,
        context: context.clone(),
        binding: binding.clone(),
        action,
    };
    let list = ticket(Action::Devices(folder.clone()));
    let check = ticket(Action::Check(folder.clone(), target.clone()));
    let mut queries = Queries::default();
    let start =
        |q: &mut Queries, t: &QueryTicket| q.start(t.clone(), tokio::sync::watch::channel(false).0);
    let finish = |q: &mut Queries, result| {
        let (t, _) = q.pending.take().unwrap();
        q.finish(t, result);
    };
    assert!(queries.status(&context, &folder).is_none());
    start(&mut queries, &list);
    let pending = queries.status(&context, &folder).unwrap();
    assert_eq!(pending.headline, "Finding connected devices…");
    assert!(pending.details.is_empty());
    assert!(queries.status(&context, &other).is_none());
    assert!(queries.status(&other_context, &folder).is_none());
    finish(&mut queries, QueryResult::Devices(Vec::new()));
    assert!(queries.listed(&context, &folder).unwrap().is_empty());
    assert!(queries.status(&context, &folder).is_none());
    start(&mut queries, &list);
    finish(&mut queries, QueryResult::Devices(vec![target.clone()]));
    assert_eq!(
        queries.listed(&context, &folder).unwrap(),
        std::slice::from_ref(&target)
    );
    assert!(queries.status(&context, &folder).is_none());
    start(&mut queries, &check);
    let pending = queries.status(&context, &folder).unwrap();
    assert_eq!(pending.headline, "Checking device…");
    assert_eq!(
        pending.details,
        [format!("Device {}", short_id(&target.device_id))]
    );
    assert!(queries.status(&context, &other).is_none());
    let mut collision = target.clone();
    collision.account_public_key.replace_range(8..9, "1");
    let colliding = [target.clone(), collision.clone()];
    let labels = peer_labels(None, &colliding);
    assert_ne!(
        check_control(&folder, &target),
        check_control(&folder, &collision)
    );
    assert_ne!(labels[0], labels[1]);
    for (label, peer) in labels.iter().zip(&colliding) {
        assert!(label.contains(&full_identity(peer)));
    }
    assert!(display_name("Studio\nAccount: other").is_none());
    assert!(display_name("Fake\u{202e} device").is_none());
    let compared = |report| QueryResult::Compared {
        check: Box::new(NativeFolderActionCheck {
            report,
            action_counts: None,
        }),
        received: Instant::now(),
        lifetime: None,
    };
    let mut wrong_target = report.clone();
    wrong_target.target.generation += 1;
    finish(&mut queries, compared(wrong_target));
    let failed = queries.status(&context, &folder).unwrap();
    assert_eq!(failed.headline, "Device check unavailable");
    assert_eq!(failed.details, pending.details);
    assert!(queries.status(&other_context, &folder).is_none());
    assert!(queries.listed(&context, &folder).unwrap().contains(&target));
    start(&mut queries, &check);
    let mut unavailable = report.clone();
    unavailable.peer = centeral_sdk::native_folder_session::NativeCompletedPeerState::Unavailable {
        reason: "fixture".into(),
    };
    finish(&mut queries, compared(unavailable));
    let unavailable = queries.status(&context, &folder).unwrap();
    assert_eq!(unavailable.headline, "Comparison unavailable");
    assert_eq!(
        unavailable.details[0],
        format!("Checked device: Device {}", short_id(&target.device_id))
    );
    start(&mut queries, &check);
    finish(&mut queries, compared(report.clone()));
    assert_eq!(
        queries.status(&context, &folder).unwrap().headline,
        "Other device reported a sync in progress"
    );
    start(&mut queries, &list);
    finish(&mut queries, QueryResult::Unavailable);
    assert!(queries.listed(&context, &folder).is_none());
    assert_eq!(
        queries.status(&context, &folder).unwrap().headline,
        "Device list unavailable"
    );
    start(&mut queries, &list);
    finish(&mut queries, QueryResult::Devices(vec![target]));
    assert!(queries.status(&context, &folder).is_none());

    // An exact still-enrolled binding with a closed transport cannot publish data or retry.
    start(&mut queries, &check);
    let (lost, _) = queries.pending.take().unwrap();
    queries.finish_for_binding(lost, compared(report.clone()), Some((&binding, true)));
    assert_eq!(
        queries.status(&context, &folder).unwrap().headline,
        "Device reporting session closed"
    );
    assert!(queries.listed(&context, &folder).is_none());
    let mut replacement = binding.clone();
    replacement.attachment_incarnation.push('2');
    start(&mut queries, &check);
    let (lost, _) = queries.pending.take().unwrap();
    queries.finish_for_binding(lost, compared(report.clone()), Some((&replacement, false)));
    assert!(queries.status(&context, &folder).is_none());

    // Exercise Finished after explicit retirement has removed the binding altogether.
    state.completed_queries = queries;
    let mut lost = check;
    lost.sequence = state.completed_queries.revision;
    start(&mut state.completed_queries, &lost);
    assert!(
        state
            .native_runs
            .retained_binding(&context, &folder)
            .is_none()
    );
    let _ = update(
        &mut state,
        QueryMessage::Finished(Box::new(lost), compared(report)),
    );
    assert!(state.completed_queries.joined());
    assert!(state.completed_queries.status(&context, &folder).is_none());
}

#[cfg(test)]
#[test]
fn explicit_device_reports_retire_with_their_authenticated_connection() {
    use centeral_sdk::protocol::{ConnectionMetricRecord, ConnectionRoute};
    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let context = state.context.clone().unwrap();
    let queries = &state.completed_queries;
    let [first, second] = queries.observations.as_slice() else {
        panic!("both explicit reports must stay available");
    };
    assert_ne!(first.target, second.target);
    assert!(first.status.received() < second.status.received());
    let metric = |peer: &PeerManagedRunTarget, generation| ConnectionMetricRecord {
        account_public_key: peer.account_public_key.clone(),
        device_id: peer.device_id.clone(),
        generation,
        route: ConnectionRoute::Unknown,
        remote_endpoint: None,
        selected_local_candidate: None,
        transport_socket: None,
        sent_frame_bytes: 0,
        received_frame_bytes: 0,
        sent_frames: 0,
        received_frames: 0,
        connected_elapsed_ms: 0,
    };
    let old_metrics = first.status.received() - Duration::from_millis(1);
    let now = second.status.received();
    let mut inverse = query_panel_fixture(QueryPanelFixture::Together, false);
    let inverse_context = inverse.context.clone().unwrap();
    let first_target = first.target.clone();
    let first_connected = metric(&first_target, first_target.generation);
    let latest_replaced = metric(&second.target, second.target.generation + 1);
    let latest = inverse.completed_queries.shown.as_ref().unwrap().0.clone();
    let inverse_now = inverse.completed_queries.observations[1].status.received();
    observed_connections(
        &mut inverse,
        &inverse_context,
        &[first_connected.clone(), latest_replaced],
        inverse_now,
    );
    let surviving = &inverse.completed_queries;
    assert!(
        surviving.shown.is_none(),
        "the lost latest presentation must retire"
    );
    assert_eq!(surviving.observations.len(), 1);
    assert_eq!(surviving.observations[0].target, first_target);
    assert_eq!(
        surviving
            .listed(&inverse_context, latest.action.set())
            .unwrap()
            .len(),
        2
    );

    // Starting a check clears `shown` by design. A stale observation from a
    // different peer cannot cancel the current check.
    let mut rechecking = query_panel_fixture(QueryPanelFixture::Together, false);
    let rechecking_context = rechecking.context.clone().unwrap();
    let rechecking_now = rechecking.completed_queries.observations[1]
        .status
        .received();
    let mut pending = rechecking
        .completed_queries
        .shown
        .as_ref()
        .unwrap()
        .0
        .clone();
    pending.action = Action::Check(pending.action.set().clone(), first_target);
    pending.sequence = rechecking.completed_queries.revision;
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    rechecking.completed_queries.start(pending.clone(), cancel);
    assert_eq!(rechecking.completed_queries.observations.len(), 1);
    observed_connections(
        &mut rechecking,
        &rechecking_context,
        &[first_connected],
        rechecking_now,
    );
    assert!(rechecking.completed_queries.observations.is_empty());
    assert_eq!(
        rechecking
            .completed_queries
            .pending
            .as_ref()
            .map(|(ticket, _)| ticket),
        Some(&pending)
    );
    assert!(!*cancelled.borrow());

    let second = second.target.clone();
    let connected = metric(&second, second.generation);
    let replaced = metric(&first.target, first.target.generation + 1);
    observed_connections(&mut state, &context, &[], old_metrics);
    assert_eq!(
        state.completed_queries.observations.len(),
        2,
        "pre-report measurements do not retire observations"
    );
    observed_connections(&mut state, &context, &[replaced, connected], now);
    assert_eq!(state.completed_queries.observations.len(), 1);
    assert_eq!(state.completed_queries.observations[0].target, second);
    observed_connections(&mut state, &context, &[], now);
    assert!(state.completed_queries.observations.is_empty());
    assert!(state.completed_queries.shown.is_none());

    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let (retry, _) = state.completed_queries.shown.clone().unwrap();
    state
        .completed_queries
        .start(retry, tokio::sync::watch::channel(false).0);
    assert_eq!(
        state.completed_queries.observations.len(),
        1,
        "a retry hides only that device's former report"
    );
    state.completed_queries.invalidate();
    assert!(
        state.completed_queries.observations.is_empty(),
        "invalidation also clears earlier observations"
    );
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum QueryPanelFixture {
    Idle,
    Finding,
    Empty,
    Listed,
    Checking,
    Failed,
    Progress,
    Closed,
    Together,
}

#[cfg(test)]
pub(crate) fn query_panel_fixture(stage: QueryPanelFixture, split: bool) -> State {
    let mut state = super::native_running_files_render_fixture(None);
    if split {
        let sets = &mut state.snapshot.as_mut().unwrap().sets;
        for digit in ["2", "3"] {
            let mut other = sets[0].clone();
            other.id = digit.repeat(32);
            other.name = format!("Fixture folder {digit}");
            sets.push(other);
        }
        super::resize_overview(&mut state, true);
    }
    let queries = &mut state.completed_queries;
    let (
        ticket,
        QueryResult::Compared {
            mut check,
            received,
            ..
        },
    ) = queries.shown.take().unwrap()
    else {
        panic!("expected the isolated Files report fixture");
    };
    queries.render_binding = Some(ticket.binding.clone());
    if matches!(stage, QueryPanelFixture::Idle) {
        return state;
    }
    let set = ticket.action.set().clone();
    let mut listing = ticket.clone();
    listing.action = Action::Devices(set);
    if matches!(stage, QueryPanelFixture::Finding) {
        queries.start(listing, tokio::sync::watch::channel(false).0);
        return state;
    }
    if matches!(stage, QueryPanelFixture::Empty) {
        queries.finish(listing, QueryResult::Devices(Vec::new()));
        return state;
    }
    let target = &check.report.target;
    let mut devices = vec![target.clone()];
    if matches!(
        stage,
        QueryPanelFixture::Listed
            | QueryPanelFixture::Checking
            | QueryPanelFixture::Failed
            | QueryPanelFixture::Together
    ) {
        devices.push(PeerManagedRunTarget {
            device_id: "e".repeat(64),
            ..target.clone()
        });
    }
    if matches!(stage, QueryPanelFixture::Listed) {
        devices.extend([
            PeerManagedRunTarget {
                account_public_key: "a".repeat(64),
                device_id: "b".repeat(64),
                ..target.clone()
            },
            PeerManagedRunTarget {
                account_public_key: "f".repeat(64),
                device_id: "f".repeat(64),
                ..target.clone()
            },
        ]);
    }
    if matches!(stage, QueryPanelFixture::Failed) {
        devices.push(PeerManagedRunTarget {
            account_public_key: "a".repeat(64),
            device_id: "b".repeat(64),
            ..target.clone()
        });
    }
    queries.finish(listing, QueryResult::Devices(devices));
    match stage {
        QueryPanelFixture::Idle
        | QueryPanelFixture::Finding
        | QueryPanelFixture::Empty
        | QueryPanelFixture::Listed => {}
        QueryPanelFixture::Checking => queries.start(ticket, tokio::sync::watch::channel(false).0),
        QueryPanelFixture::Failed => {
            let mut second = target.clone();
            second.device_id = "e".repeat(64);
            let mut retry = ticket;
            retry.action = Action::Check(retry.action.set().clone(), second);
            queries.finish(retry, QueryResult::Unavailable);
        }
        QueryPanelFixture::Progress => {
            check.action_counts = Some(centeral_sdk::folder_run::FolderActionCounts {
                handled: 1,
                planned: 2,
            });
            queries.finish(
                ticket,
                QueryResult::Compared {
                    check,
                    received,
                    lifetime: None,
                },
            );
        }
        QueryPanelFixture::Together => {
            let mut other = (*check).clone();
            other.report.target.device_id = "e".repeat(64);
            other.report.peer =
                centeral_sdk::native_folder_session::NativeCompletedPeerState::Completed {
                    view: other.report.local.clone().unwrap(),
                    peer_age_ms: 9_000,
                };
            check.action_counts = Some(centeral_sdk::folder_run::FolderActionCounts {
                handled: 1,
                planned: 2,
            });
            queries.finish(
                ticket.clone(),
                QueryResult::Compared {
                    check,
                    received: received - Duration::from_secs(10),
                    lifetime: None,
                },
            );
            let mut second = ticket;
            second.action = Action::Check(second.action.set().clone(), other.report.target.clone());
            queries.start(second.clone(), tokio::sync::watch::channel(false).0);
            let (second, _) = queries.pending.take().unwrap();
            queries.render_binding = Some(second.binding.clone());
            queries.finish(
                second,
                QueryResult::Compared {
                    check: Box::new(other),
                    received,
                    lifetime: None,
                },
            );
        }
        QueryPanelFixture::Closed => {
            let original = ticket.binding.clone();
            queries.finish_for_binding(ticket, QueryResult::Unavailable, Some((&original, true)));
        }
    }
    state
}

#[cfg(test)]
#[path = "files_completed_refresh_tests.rs"]
mod refresh_tests;
