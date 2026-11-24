//! Private candidate: desktop managed application folders. No I/O in this reducer.
//! The shell must retain the admitted job through Provider retirement; dropping a
//! task is not completion. Durable mutations are executed by the registry owner.
use super::Context;
use super::managed_registry::{LocalReview, PendingApproval};
use centeral_sdk::managed_sync::{ManagedSyncRequestRecord, ManagedSyncStatus};
use centeralsync_core::{SyncMode, SyncSet};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub id: String,
    pub revision: u64,
    pub account_id: String,
    pub application_id: String,
    pub application_name: String,
    pub sync_point_id: String,
    pub local_root: PathBuf,
    pub mode: SyncMode,
    pub enabled: bool,
    pub stopped: bool,
    /// Durable registry status; restart must not replay an unknown result.
    pub needs_review: bool,
    pub set: Option<SyncSet>,
    pub last_result: Option<String>,
    /// Local completion after the engine, owned transport and native acknowledgment.
    /// Old registries have no such history; engine timestamps are not a substitute.
    #[serde(default)]
    pub last_completed_sync_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Refresh,
    Peer(PeerAction),
    Approve(LocalReview),
    ResolveApproval(PendingApproval),
    CancelApproval(PendingApproval),
    StopApplication(String),
    Decline(ManagedSyncRequestRecord),
    Recover(Attachment),
    FinishSetup(Attachment),
    AcknowledgeDrain(Attachment),
    Sync(Attachment),
    Pause(Attachment),
    Resume(Attachment),
    Stop(Attachment),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub serial: u64,
    pub context: Context,
    pub action: Action,
}

/// Exact ephemeral scope for an explicit device-report observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerBinding {
    pub context: Context,
    pub attachment: Attachment,
    pub request: ManagedSyncRequestRecord,
    pub bundle: centeral_sdk::folder_run::FolderRunBundle,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerAction {
    Toggle(Box<Attachment>),
    Select {
        binding: Box<PeerBinding>,
        generation: u64,
        target: centeral::service::PeerManagedRunTarget,
    },
    Inventory {
        binding: Box<PeerBinding>,
        generation: u64,
    },
    Details {
        binding: Box<PeerBinding>,
        generation: u64,
    },
    Check {
        binding: Box<PeerBinding>,
        generation: u64,
        target: centeral::service::PeerManagedRunTarget,
    },
}
impl PeerAction {
    pub fn attachment(&self) -> &Attachment {
        match self {
            Self::Toggle(row) => row,
            Self::Select { binding, .. }
            | Self::Inventory { binding, .. }
            | Self::Details { binding, .. }
            | Self::Check { binding, .. } => &binding.attachment,
        }
    }
    pub fn binding(&self) -> Option<(&PeerBinding, u64)> {
        match self {
            Self::Toggle(_) => None,
            Self::Select {
                binding,
                generation,
                ..
            }
            | Self::Inventory {
                binding,
                generation,
            }
            | Self::Details {
                binding,
                generation,
            }
            | Self::Check {
                binding,
                generation,
                ..
            } => Some((binding.as_ref(), *generation)),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerCandidate {
    pub target: centeral::service::PeerManagedRunTarget,
    pub label: String,
    /// Public IDs belong only in this deliberate exact-device chooser.
    pub needs_identity: bool,
}
#[derive(Clone, Debug)]
pub enum PeerOutcome {
    NotChecked,
    Report(Box<centeral::service::PeerManagedRunReport>),
    Unsupported,
    Unavailable,
    Cancelled,
}
#[derive(Clone, Debug)]
pub struct PeerView {
    pub binding: PeerBinding,
    pub generation: u64,
    pub candidates: Vec<PeerCandidate>,
    pub inventory_current: bool,
    pub show_identities: bool,
    pub inventory_error: Option<String>,
    pub selected: Option<centeral::service::PeerManagedRunTarget>,
    pub outcome: PeerOutcome,
    pub completed_pair: Option<CompletedPair>,
    pub overview: Vec<PeerOverview>,
}
#[derive(Clone, Debug)]
pub struct PeerOverview {
    pub target: centeral::service::PeerManagedRunTarget,
    pub run: PeerObservedRun,
    pub received: std::time::Instant,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerObservedRun {
    Running,
    Completed {
        conflicts: u64,
        preserved_local: u64,
    },
}
#[derive(Clone, Debug)]
pub struct CompletedPair {
    pub local: centeral_sdk::folder_run::LocalCompletedFolderView,
    pub captured_at: std::time::Instant,
}
#[derive(Clone, Debug)]
pub enum PeerResult {
    CompletedReport {
        report: Box<centeral::service::PeerManagedRunReport>,
        local: Option<CompletedPair>,
    },
    Inventory(Vec<PeerCandidate>),
    Unsupported,
    Unavailable,
    Cancelled,
}

/// Ephemeral Provider observation. Never written into the attachment registry.
#[derive(Clone, Debug)]
pub struct LocalRunReport {
    pub request: ManagedSyncRequestRecord,
    pub status: centeral::service::ManagedLocalRunStatus,
    pub captured_at: std::time::Instant,
}

pub(super) fn report_request_matches(row: &Attachment, request: &ManagedSyncRequestRecord) -> bool {
    row.enabled
        && !row.stopped
        && !row.needs_review
        && request.status == ManagedSyncStatus::Approved
        && request.attachment_id.as_deref() == Some(row.id.as_str())
        && request.revision == row.revision
        && request.app_id == row.application_id
        && request.intent.expected_account == row.account_id
        && request.intent.descriptor.set_id() == row.sync_point_id
        && request.selected_mode
            == Some(match row.mode {
                SyncMode::SendReceive => centeral_sdk::managed_sync::ManagedSyncMode::SendReceive,
                SyncMode::SendOnly => centeral_sdk::managed_sync::ManagedSyncMode::SendOnly,
                SyncMode::ReceiveOnly => centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly,
            })
        && row.set.as_ref().is_some_and(|set| {
            set.id == row.sync_point_id
                && set.account_id.as_deref() == Some(row.account_id.as_str())
                && set.local_root == row.local_root
                && set.mode == row.mode
                && set.enabled
        })
}

impl LocalRunReport {
    fn matches(&self, row: &Attachment) -> bool {
        if !report_request_matches(row, &self.request) {
            return false;
        }
        if let centeral::service::ManagedLocalRunStatus::Current {
            observation: centeral::service::ManagedLocalRunObservation::LocalCompleted(completed),
            ..
        } = &self.status
        {
            return centeral_sdk::folder_run::FolderRunBundle::from_resources(
                &self.request.app_id,
                self.request.intent.descriptor.set_id(),
                &self.request.intent.expected_bundle,
            )
            .is_some_and(|bundle| completed.bundle == bundle)
                && Some(completed.mode) == self.request.selected_mode;
        }
        true
    }
}

/// Durable registry snapshot plus separately bound ephemeral local reports.
/// Loaded only by the serialized registry executor.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub account_id: String,
    pub attachments: Vec<Attachment>,
    pub requests: Vec<ManagedSyncRequestRecord>,
    pub pending_approvals: Vec<PendingApproval>,
    pub local_reports: Vec<LocalRunReport>,
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub peer: Option<PeerResult>,
    pub ticket: Ticket,
    /// The action's outcome is distinct from a later registry refresh failure.
    pub operation: Result<String, String>,
    pub snapshot: Result<Snapshot, String>,
}

#[derive(Debug, Default)]
pub struct State {
    context: Option<Context>,
    serial: u64,
    attachments: Vec<Attachment>,
    requests: Vec<ManagedSyncRequestRecord>,
    pending_approvals: Vec<PendingApproval>,
    local_reports: Vec<LocalRunReport>,
    loaded: bool,
    peer: Option<PeerView>,
    peer_pending: Option<Ticket>,
    peer_revision: u64,
    pending: Option<Ticket>,
    /// User pause/stop immediately closes admission, then drains current work.
    deferred: Option<Action>,
    error: Option<String>,
    retiring_error: Option<String>,
    auto_blocked: std::collections::BTreeSet<String>,
    held_apps: std::collections::BTreeSet<String>,
}

impl State {
    pub fn context(&self) -> Option<&Context> {
        self.context.as_ref()
    }
    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }
    pub fn requests(&self) -> &[ManagedSyncRequestRecord] {
        &self.requests
    }
    pub fn pending_approvals(&self) -> &[PendingApproval] {
        &self.pending_approvals
    }
    /// Presentation only. Report availability never admits or blocks an action.
    pub fn local_report(&self, row: &Attachment) -> Option<&LocalRunReport> {
        if !self.current(row) || self.application_held(&row.application_id) {
            return None;
        }
        let mut matches = self.local_reports.iter().filter(|report| {
            report.matches(row)
                && self
                    .requests
                    .iter()
                    .filter(|request| *request == &report.request)
                    .count()
                    == 1
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub fn observe_completed_connections(
        &mut self,
        context: &Context,
        records: &[centeral_sdk::protocol::ConnectionMetricRecord],
        started: std::time::Instant,
    ) -> bool {
        if self.context.as_ref() != Some(context) {
            return false;
        }
        let overview_changed = self.peer.as_mut().is_some_and(|peer| {
            let before = peer.overview.len();
            peer.overview.retain(|sample| {
                if started < sample.received {
                    return true;
                }
                let mut current = records.iter().filter(|record| {
                    record.account_public_key == sample.target.account_public_key
                        && record.device_id == sample.target.device_id
                });
                current
                    .next()
                    .is_some_and(|record| record.generation == sample.target.generation)
                    && current.next().is_none()
            });
            before != peer.overview.len()
        });
        let retired = self.peer.as_ref().is_some_and(|peer| {
            let PeerOutcome::Report(report) = &peer.outcome else {
                return false;
            };
            let mut current = records.iter().filter(|record| {
                record.account_public_key == report.account_public_key
                    && record.device_id == report.device_id
            });
            let exact = current
                .next()
                .is_some_and(|record| record.generation == report.generation)
                && current.next().is_none();
            started >= report.received && !exact
        });
        if retired {
            self.peer_revision = self.peer_revision.saturating_add(1);
            if let Some(peer) = self.peer.as_mut() {
                peer.completed_pair = None;
                peer.outcome = PeerOutcome::Unavailable;
                peer.inventory_current = false;
                peer.generation = self.peer_revision;
            }
        }
        retired || overview_changed
    }

    pub fn peer_revision(&self) -> u64 {
        self.peer_revision
    }
    pub fn peer_pending(&self) -> Option<&Ticket> {
        self.peer_pending.as_ref()
    }
    pub fn peer_attachment(&self) -> Option<&Attachment> {
        self.peer.as_ref().map(|peer| &peer.binding.attachment)
    }
    pub fn hide_peer(&mut self) {
        if self.peer.take().is_some() {
            self.peer_revision = self.peer_revision.saturating_add(1);
        }
        // Keep peer_pending until the exact owned observation returns.
    }
    pub fn peer_binding(&self, row: &Attachment) -> Option<PeerBinding> {
        if !self.current(row) || self.application_held(&row.application_id) {
            return None;
        }
        let mut requests = self
            .requests
            .iter()
            .filter(|request| report_request_matches(row, request));
        let request = requests.next()?;
        if requests.next().is_some() {
            return None;
        }
        let bundle = centeral_sdk::folder_run::FolderRunBundle::from_resources(
            &request.app_id,
            request.intent.descriptor.set_id(),
            &request.intent.expected_bundle,
        )?;
        Some(PeerBinding {
            context: self.context.clone()?,
            attachment: row.clone(),
            request: request.clone(),
            bundle,
        })
    }
    pub fn peer_view(&self, row: &Attachment) -> Option<&PeerView> {
        self.peer
            .as_ref()
            .filter(|peer| self.peer_binding(row).as_ref() == Some(&peer.binding))
    }
    pub fn peer_action_current(&self, action: &PeerAction) -> bool {
        let row = action.attachment();
        let peer = self
            .peer_view(row)
            .filter(|peer| action.binding() == Some((&peer.binding, peer.generation)));
        match action {
            PeerAction::Toggle(row) => self.peer_binding(row).is_some(),
            PeerAction::Select { target, .. } => peer.is_some_and(|peer| {
                peer.inventory_current
                    && peer
                        .candidates
                        .iter()
                        .filter(|c| {
                            &c.target == target && (!c.needs_identity || peer.show_identities)
                        })
                        .count()
                        == 1
            }),
            PeerAction::Details { .. } => peer.is_some(),
            PeerAction::Inventory { .. } => {
                peer.is_some() && self.peer_pending.is_none() && self.deferred.is_none()
            }
            PeerAction::Check { target, .. } => peer.is_some_and(|peer| {
                self.peer_pending.is_none()
                    && self.deferred.is_none()
                    && peer.inventory_current
                    && peer.selected.as_ref() == Some(target)
                    && peer
                        .candidates
                        .iter()
                        .filter(|c| &c.target == target)
                        .count()
                        == 1
            }),
        }
    }
    /// Presentation controls may cancel an observation while its ticket stays owned.
    pub fn peer_control(&mut self, action: &PeerAction) -> bool {
        if !self.peer_action_current(action) {
            return false;
        }
        match action {
            PeerAction::Toggle(row) => {
                let Some(binding) = self.peer_binding(row) else {
                    return false;
                };
                let opened = self.peer_view(row).is_some();
                self.peer_revision = self.peer_revision.saturating_add(1);
                self.peer = if opened {
                    None
                } else {
                    Some(PeerView {
                        binding,
                        generation: self.peer_revision,
                        candidates: Vec::new(),
                        inventory_current: false,
                        show_identities: false,
                        inventory_error: None,
                        selected: None,
                        outcome: PeerOutcome::NotChecked,
                        completed_pair: None,
                        overview: Vec::new(),
                    })
                };
                true
            }
            PeerAction::Details { .. } => {
                let Some(peer) = self.peer.as_mut() else {
                    return false;
                };
                peer.show_identities = !peer.show_identities;
                self.peer_revision = self.peer_revision.saturating_add(1);
                true
            }
            PeerAction::Select { target, .. } => {
                let Some(peer) = self.peer.as_mut() else {
                    return false;
                };
                if peer.selected.as_ref() == Some(target) {
                    return false;
                }
                peer.selected = Some(target.clone());
                peer.outcome = PeerOutcome::NotChecked;
                peer.completed_pair = None;
                self.peer_revision = self.peer_revision.saturating_add(1);
                // Selection is a new observation interval even if the same target returns later.
                peer.generation = self.peer_revision;
                true
            }
            _ => false,
        }
    }
    pub fn peer_inventory(&self, row: &Attachment) -> Option<PeerAction> {
        let peer = self.peer_view(row)?;
        Some(PeerAction::Inventory {
            binding: Box::new(peer.binding.clone()),
            generation: peer.generation,
        })
    }
    pub fn peer_check(&self, row: &Attachment) -> Option<PeerAction> {
        let peer = self.peer_view(row)?;
        Some(PeerAction::Check {
            binding: Box::new(peer.binding.clone()),
            generation: peer.generation,
            target: peer.selected.clone()?,
        })
    }
    fn finish_peer(&mut self, completion: Completion) {
        // The exact ticket has returned; no prior cancel/hide event can release it.
        self.peer_pending = None;
        let Action::Peer(action) = &completion.ticket.action else {
            return;
        };
        let Some((binding, generation)) = action.binding() else {
            return;
        };
        if self.context.as_ref() != Some(&completion.ticket.context)
            || self.peer_binding(&binding.attachment).as_ref() != Some(binding)
        {
            return;
        }
        let Some(peer) = self
            .peer
            .as_mut()
            .filter(|peer| peer.binding == *binding && peer.generation == generation)
        else {
            return;
        };
        peer.completed_pair = None;
        match (action, completion.peer.unwrap_or(PeerResult::Unavailable)) {
            (PeerAction::Check { target, .. }, PeerResult::CompletedReport { report, local })
                if peer.selected.as_ref() == Some(target)
                    && report.account_public_key == target.account_public_key
                    && report.device_id == target.device_id
                    && report.generation == target.generation
                    && report.bundle == binding.bundle =>
            {
                peer.completed_pair = local.filter(|local| {
                    local.local.view.bundle == binding.bundle
                        && report
                            .completed_view
                            .as_ref()
                            .is_some_and(|view| view.bundle == binding.bundle)
                });
                use centeral::service::PeerManagedRunStatus;
                let run = match &report.status {
                    PeerManagedRunStatus::ReportedRunning { .. } => Some(PeerObservedRun::Running),
                    PeerManagedRunStatus::ReportedCompleted {
                        conflicts,
                        preserved_local,
                        ..
                    } => Some(PeerObservedRun::Completed {
                        conflicts: *conflicts,
                        preserved_local: *preserved_local,
                    }),
                    PeerManagedRunStatus::Unavailable => None,
                };
                if let Some(run) = run {
                    peer.overview.retain(|sample| &sample.target != target);
                    peer.overview.push(PeerOverview {
                        target: target.clone(),
                        run,
                        received: report.received,
                    });
                }
                peer.outcome = PeerOutcome::Report(report);
            }
            (_, PeerResult::Cancelled) => peer.outcome = PeerOutcome::Cancelled,
            (PeerAction::Inventory { .. }, PeerResult::Inventory(candidates)) => {
                let mut ids = std::collections::BTreeSet::new();
                if candidates.iter().any(|c| {
                    !ids.insert((
                        c.target.account_public_key.clone(),
                        c.target.device_id.clone(),
                        c.target.generation,
                    ))
                }) {
                    peer.inventory_current = false;
                    peer.inventory_error = Some("Device list changed. Refresh devices.".into());
                } else {
                    if peer
                        .selected
                        .as_ref()
                        .is_some_and(|selected| !candidates.iter().any(|c| &c.target == selected))
                    {
                        peer.selected = None;
                        peer.outcome = PeerOutcome::NotChecked;
                    }
                    peer.overview.retain(|sample| {
                        candidates
                            .iter()
                            .any(|candidate| candidate.target == sample.target)
                    });
                    peer.candidates = candidates;
                    peer.inventory_current = true;
                    peer.inventory_error = None;
                }
            }
            (PeerAction::Check { .. }, PeerResult::Unsupported) => {
                peer.outcome = PeerOutcome::Unsupported
            }
            (PeerAction::Inventory { .. }, _) => {
                peer.inventory_current = false;
                peer.inventory_error =
                    Some("Devices are unavailable. Refresh devices to try again.".into());
            }
            _ => peer.outcome = PeerOutcome::Unavailable,
        }
        self.peer_revision = self.peer_revision.saturating_add(1);
    }

    pub fn loaded(&self) -> bool {
        self.loaded
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn pending(&self) -> Option<&Ticket> {
        self.pending.as_ref()
    }
    pub fn deferred(&self) -> Option<&Action> {
        self.deferred.as_ref()
    }
    pub fn is_quiescent(&self) -> bool {
        self.pending.is_none() && self.peer_pending.is_none()
    }
    pub fn data_is_quiescent(&self) -> bool {
        self.pending.is_none()
    }
    pub fn shutdown_error(&self) -> Option<&str> {
        self.retiring_error.as_deref()
    }

    pub fn set_context(&mut self, next: Option<Context>) {
        if self.context == next {
            return;
        }
        self.context = next;
        self.loaded = false;
        self.attachments.clear();
        self.requests.clear();
        self.pending_approvals.clear();
        self.local_reports.clear();
        self.peer = None;
        self.peer_revision = self.peer_revision.saturating_add(1);
        self.error = None;
        self.auto_blocked.clear();
        self.held_apps.clear();
        // Deferred intent belongs to its original account and must not become a
        // mutation against a replacement Provider. The UI must review it again.
        self.deferred = None;
        // Keep pending even when context becomes None. Its matching completion
        // is the only event that clears the shell's retirement barrier.
    }

    fn current(&self, expected: &Attachment) -> bool {
        self.loaded
            && self
                .context
                .as_ref()
                .is_some_and(|c| c.account_id == expected.account_id)
            && self
                .attachments
                .iter()
                .filter(|a| a.id == expected.id)
                .count()
                == 1
            && self.attachments.iter().any(|a| a == expected)
    }

    pub fn can_sync(&self, row: &Attachment) -> bool {
        self.pending.is_none()
            && self.deferred.is_none()
            && self.current(row)
            && row.enabled
            && !row.stopped
            && row.set.is_some()
            && !self.held_apps.contains(&row.application_id)
    }

    pub fn can_change(&self, row: &Attachment) -> bool {
        self.pending.is_none() && self.deferred.is_none() && self.current(row) && !row.stopped
    }

    pub fn can_auto_sync(&self, row: &Attachment) -> bool {
        self.can_sync(row) && !row.needs_review && !self.auto_blocked.contains(&row.id)
    }
    pub fn can_recover(&self, row: &Attachment) -> bool {
        self.can_change(row) && row.needs_review
    }
    pub fn can_finish_setup(&self, row: &Attachment) -> bool {
        self.can_change(row)
            && (row.set.is_none() || row.needs_review)
            && row.enabled
            && !self.held_apps.contains(&row.application_id)
    }

    pub fn hold_application(&mut self, app_id: &str) -> bool {
        if !centeral_sdk::protocol::validate_app_id(app_id) {
            return false;
        }
        self.held_apps.insert(app_id.to_owned());
        self.local_reports
            .retain(|report| report.request.app_id != app_id);
        if self
            .peer
            .as_ref()
            .is_some_and(|peer| peer.binding.attachment.application_id == app_id)
        {
            self.peer = None;
            self.peer_revision = self.peer_revision.saturating_add(1);
        }
        true
    }

    pub fn application_held(&self, app_id: &str) -> bool {
        self.held_apps.contains(app_id)
    }
    pub fn can_acknowledge_deferred(&self, current: &Attachment) -> bool {
        self.pending.is_none()
            && self.current(current)
            && match &self.deferred {
                Some(Action::Pause(before)) => {
                    before.id == current.id
                        && before.account_id == current.account_id
                        && !current.enabled
                }
                Some(Action::Stop(before)) => {
                    before.id == current.id
                        && before.account_id == current.account_id
                        && current.stopped
                }
                _ => false,
            }
    }
    pub fn acknowledge_deferred(&mut self, current: &Attachment) -> bool {
        if !self.can_acknowledge_deferred(current) {
            return false;
        }
        self.deferred = None;
        true
    }
    pub(super) fn report_error(&mut self, message: String) {
        self.error = Some(message);
    }

    pub fn can_remove_application(&self, app_id: &str) -> bool {
        self.loaded
            && self.pending.is_none()
            && self.held_apps.contains(app_id)
            && self
                .attachments
                .iter()
                .filter(|r| r.application_id == app_id)
                .all(|r| r.stopped)
            && !self
                .pending_approvals
                .iter()
                .any(|p| p.review.request.app_id == app_id)
            && self
                .requests
                .iter()
                .filter(|r| r.app_id == app_id)
                .all(|r| r.status.is_terminal())
    }

    pub fn admit(&mut self, action: Action) -> Option<Ticket> {
        if let Action::Peer(peer) = &action {
            if !matches!(
                peer,
                PeerAction::Inventory { .. } | PeerAction::Check { .. }
            ) || !self.peer_action_current(peer)
            {
                return None;
            }
            self.serial = self.serial.checked_add(1)?;
            let ticket = Ticket {
                serial: self.serial,
                context: self.context.clone()?,
                action,
            };
            self.peer_pending = Some(ticket.clone());
            return Some(ticket);
        }
        let stop_held_app = match (&action, &self.deferred) {
            (Action::StopApplication(app), Some(Action::Pause(row) | Action::Stop(row))) => {
                app == &row.application_id
            }
            _ => false,
        };
        if self.pending.is_some()
            || (self.deferred.is_some() && action != Action::Refresh && !stop_held_app)
        {
            return None;
        }
        let context = self.context.clone()?;
        let eligible = match &action {
            Action::Refresh => true,
            Action::Peer(action) => {
                matches!(
                    action,
                    PeerAction::Inventory { .. } | PeerAction::Check { .. }
                ) && self.peer_action_current(action)
            }
            Action::Approve(review) => {
                self.loaded
                    && review.caller_relinquished
                    && !self.held_apps.contains(&review.request.app_id)
                    && review.request.status == ManagedSyncStatus::Pending
                    && review.request.intent.expected_account == context.account_id
                    && self
                        .requests
                        .iter()
                        .filter(|r| *r == &review.request)
                        .count()
                        == 1
                    && !self.pending_approvals.iter().any(|p| {
                        p.review.request.app_id == review.request.app_id
                            && p.review.request.operation_id == review.request.operation_id
                    })
            }
            Action::ResolveApproval(pending) => {
                self.loaded
                    && !self.held_apps.contains(&pending.review.request.app_id)
                    && pending.review.request.intent.expected_account == context.account_id
                    && self
                        .pending_approvals
                        .iter()
                        .filter(|p| *p == pending)
                        .count()
                        == 1
            }
            Action::CancelApproval(pending) => {
                self.loaded
                    && pending.review.request.intent.expected_account == context.account_id
                    && self
                        .pending_approvals
                        .iter()
                        .filter(|p| *p == pending)
                        .count()
                        == 1
            }
            Action::StopApplication(app_id) => self.loaded && self.held_apps.contains(app_id),
            Action::Decline(request) => {
                self.loaded
                    && request.status == ManagedSyncStatus::Pending
                    && request.intent.expected_account == context.account_id
                    && self.requests.iter().filter(|r| *r == request).count() == 1
                    && !self.pending_approvals.iter().any(|p| {
                        p.review.request.app_id == request.app_id
                            && p.review.request.operation_id == request.operation_id
                    })
            }
            Action::Recover(row) => self.can_recover(row),
            Action::FinishSetup(row) => self.can_finish_setup(row),
            Action::AcknowledgeDrain(_) => false,
            Action::Sync(row) => self.can_sync(row),
            Action::Pause(row) => self.can_change(row) && row.enabled,
            Action::Resume(row) => {
                self.can_change(row)
                    && !row.enabled
                    && !self.held_apps.contains(&row.application_id)
            }
            Action::Stop(row) => self.can_change(row),
        };
        if !eligible {
            return None;
        }
        if stop_held_app {
            self.deferred = None;
        }
        self.serial = self.serial.checked_add(1)?;
        let clear_error = !matches!(action, Action::Refresh | Action::Peer(_));
        let ticket = Ticket {
            serial: self.serial,
            context,
            action,
        };
        // A comparison is an observation of current completed owners, not a
        // historical completion cache that can survive subsequent admitted work.
        if let Some(peer) = self.peer.as_mut() {
            peer.completed_pair = None;
            self.peer_revision = self.peer_revision.saturating_add(1);
            peer.generation = self.peer_revision;
        }
        self.pending = Some(ticket.clone());
        if clear_error {
            self.error = None;
        }
        Some(ticket)
    }

    /// Capture an exact pause/stop intent while an owned sync is in flight.
    /// No resource or filesystem mutation occurs until that job has returned.
    pub fn request_drain(&mut self, action: Action) -> bool {
        if self.deferred.is_some() {
            return false;
        }
        let row = match &action {
            Action::Pause(row) if row.enabled => row,
            Action::Stop(row) => row,
            _ => return false,
        };
        if !self.current(row) || row.stopped {
            return false;
        }
        let Some(pending) = &self.pending else {
            return false;
        };
        if self.context.as_ref() != Some(&pending.context)
            || !matches!(&pending.action, Action::Sync(active) if active == row)
        {
            return false;
        }
        self.deferred = Some(action);
        true
    }

    /// After a changed/unknown snapshot, an explicit new review may confirm the
    /// current row. This never changes the target account or attachment ID.
    pub fn confirm_deferred(&mut self, action: Action) -> Option<Ticket> {
        if self.pending.is_some() {
            return None;
        }
        let captured = match self.deferred.as_ref()? {
            Action::Pause(row) | Action::Stop(row) => row,
            _ => return None,
        };
        let current = match &action {
            Action::Pause(row) | Action::Stop(row) => row,
            _ => return None,
        };
        if captured.id != current.id
            || captured.account_id != current.account_id
            || !self.current(current)
        {
            return None;
        }
        let prior = self.deferred.take();
        let ticket = self.admit(action);
        if ticket.is_none() {
            self.deferred = prior;
        }
        ticket
    }

    /// Returns a follow-up ticket only for a previously captured user drain
    /// intent. Failed/unknown jobs never retry automatically.
    pub fn finish(&mut self, completion: Completion) -> Option<Ticket> {
        if matches!(completion.ticket.action, Action::Peer(_)) {
            if self.peer_pending.as_ref() == Some(&completion.ticket) {
                self.finish_peer(completion);
            }
            return None;
        }
        if self.pending.as_ref() != Some(&completion.ticket) {
            return None;
        }
        self.pending = None;
        let is_current = self.context.as_ref() == Some(&completion.ticket.context);
        let failure = completion.operation.as_ref().err().cloned();
        if !is_current {
            self.retiring_error = failure.or_else(|| completion.snapshot.err());
            self.deferred = None;
            return None;
        }
        if let Action::Sync(row) = &completion.ticket.action {
            if failure.is_some() || completion.snapshot.is_err() {
                self.auto_blocked.insert(row.id.clone());
            } else {
                self.auto_blocked.remove(&row.id);
            }
        }
        self.error = failure.or_else(|| self.error.take());
        // This accepted ticket replaces the entire observation interval. A
        // failed refresh must not keep a prior success looking current.
        self.local_reports.clear();
        match completion.snapshot {
            Ok(snapshot) if snapshot.account_id == completion.ticket.context.account_id => {
                // Reject duplicate IDs, cross-account rows, and stale attachment
                // identities instead of hiding them behind a successful refresh.
                let mut ids = std::collections::BTreeSet::new();
                let mut requests = std::collections::BTreeSet::new();
                if snapshot
                    .attachments
                    .iter()
                    .all(|a| a.account_id == snapshot.account_id && ids.insert(a.id.clone()))
                    && snapshot.requests.iter().all(|r| {
                        r.intent.expected_account == snapshot.account_id
                            && r.operation_id.is_valid()
                            && requests.insert((r.app_id.clone(), r.operation_id.clone()))
                    })
                    && snapshot.pending_approvals.iter().all(|p| {
                        p.review.request.intent.expected_account == snapshot.account_id
                            && ids.insert(p.store_id.as_str().to_owned())
                    })
                {
                    self.local_reports = snapshot
                        .local_reports
                        .iter()
                        .filter(|report| {
                            snapshot
                                .requests
                                .iter()
                                .filter(|request| *request == &report.request)
                                .count()
                                == 1
                                && snapshot
                                    .attachments
                                    .iter()
                                    .filter(|row| report.matches(row))
                                    .count()
                                    == 1
                                && snapshot
                                    .local_reports
                                    .iter()
                                    .filter(|other| {
                                        other.request.attachment_id == report.request.attachment_id
                                    })
                                    .count()
                                    == 1
                        })
                        .cloned()
                        .collect();
                    self.attachments = snapshot.attachments;
                    self.requests = snapshot.requests;
                    self.pending_approvals = snapshot.pending_approvals;
                    self.loaded = true;
                } else {
                    self.loaded = false;
                    self.append_error(
                        "Managed folder registry identity changed. Refresh before changing it.",
                    );
                }
            }
            Ok(_) => {
                self.loaded = false;
                self.append_error("Managed folder account changed. Refresh before changing it.");
            }
            Err(error) => {
                self.loaded = false;
                self.error = Some(match self.error.take() {
                    Some(operation) => format!("{operation}; status refresh also failed: {error}"),
                    None => format!("Operation finished; status refresh failed: {error}"),
                });
            }
        }
        if self.peer.as_ref().is_some_and(|peer| {
            self.peer_binding(&peer.binding.attachment).as_ref() != Some(&peer.binding)
        }) {
            self.peer = None;
            self.peer_revision = self.peer_revision.saturating_add(1);
        }
        let intent = self.deferred.as_ref()?;
        let (captured, rebuild): (&Attachment, fn(Attachment) -> Action) = match intent {
            Action::Pause(row) => (row, Action::Pause),
            Action::Stop(row) => (row, Action::Stop),
            _ => {
                self.append_error(
                    "Pending folder action could not be verified. Managed work remains paused.",
                );
                return None;
            }
        };
        let current = self
            .attachments
            .iter()
            .find(|row| self.loaded && same_approval(row, captured))
            .cloned();
        let Some(current) = current else {
            // Keep admission paused when a mutation cannot be safely completed.
            self.append_error("Sync has returned, but the current folder could not be verified. Refresh and review the pending pause or stop.");
            return None;
        };
        let action = rebuild(current);
        // Progress/result fields may advance during sync; the configuration
        // revision and every approved target field must remain unchanged.
        let retained_failure = self.error.clone();
        let ticket = self.confirm_deferred(action);
        self.error = retained_failure;
        ticket
    }

    fn append_error(&mut self, detail: &str) {
        self.error = Some(match self.error.take() {
            Some(prior) => format!("{prior}; {detail}"),
            None => detail.into(),
        });
    }
}

fn same_approval(left: &Attachment, right: &Attachment) -> bool {
    left.id == right.id
        && left.revision == right.revision
        && left.account_id == right.account_id
        && left.application_id == right.application_id
        && left.application_name == right.application_name
        && left.sync_point_id == right.sync_point_id
        && left.local_root == right.local_root
        && left.mode == right.mode
        && left.enabled == right.enabled
        && left.stopped == right.stopped
}

#[cfg(test)]
#[path = "managed_state_tests.rs"]
mod tests;

#[cfg(test)]
mod deferred_integrity_tests {
    use super::*;

    fn context() -> Context {
        Context {
            account_id: "account-a".into(),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 32123,
                token: "a".repeat(64),
            },
            config_dir: "/owned/provider".into(),
        }
    }

    #[test]
    fn invalid_deferred_action_is_retained_without_a_followup_job() {
        let context = context();
        let mut state = State::default();
        state.set_context(Some(context.clone()));
        let ticket = state.admit(Action::Refresh).unwrap();
        // An inconsistent retained intent must not be erased or dispatched as
        // a different operation when the original worker returns.
        state.deferred = Some(Action::Refresh);
        assert!(
            state
                .finish(Completion {
                    peer: None,
                    ticket,
                    operation: Ok("Refreshed".into()),
                    snapshot: Ok(Snapshot {
                        account_id: context.account_id,
                        attachments: Vec::new(),
                        requests: Vec::new(),
                        pending_approvals: Vec::new(),
                        local_reports: Vec::new(),
                    }),
                })
                .is_none()
        );
        assert!(state.pending().is_none());
        assert_eq!(state.deferred(), Some(&Action::Refresh));
        assert_eq!(
            state.error(),
            Some("Pending folder action could not be verified. Managed work remains paused.")
        );
    }

    #[test]
    fn exhausted_followup_ticket_retains_the_original_pause_intent() {
        let context = context();
        let row = Attachment {
            id: "attachment".into(),
            revision: 7,
            account_id: context.account_id.clone(),
            application_id: "org.example.browser".into(),
            application_name: "Browser".into(),
            sync_point_id: "settings-folder".into(),
            local_root: "/owned/folder".into(),
            mode: SyncMode::SendReceive,
            enabled: true,
            stopped: false,
            needs_review: false,
            set: None,
            last_result: None,
            last_completed_sync_ms: None,
        };
        let mut state = State::default();
        state.set_context(Some(context.clone()));
        let intent = Action::Pause(row.clone());
        // A refresh may revalidate a pause retained after an earlier unknown
        // snapshot. Its completion must not consume the pause if tickets run out.
        state.deferred = Some(intent.clone());
        state.serial = u64::MAX - 1;
        let ticket = state.admit(Action::Refresh).unwrap();
        assert_eq!(ticket.serial, u64::MAX);
        assert!(
            state
                .finish(Completion {
                    peer: None,
                    ticket,
                    operation: Ok("Refreshed".into()),
                    snapshot: Ok(Snapshot {
                        account_id: context.account_id,
                        attachments: vec![row.clone()],
                        requests: Vec::new(),
                        pending_approvals: Vec::new(),
                        local_reports: Vec::new(),
                    }),
                })
                .is_none()
        );
        assert!(state.pending().is_none());
        assert_eq!(state.deferred(), Some(&intent));
        assert!(!state.can_change(&row));
    }
}
