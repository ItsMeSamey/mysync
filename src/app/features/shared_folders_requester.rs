//! Retained desktop Shared folders owner. UI messages carry no filesystem authority.
//! All effects belong to the original actor; dropping an iced observation never
//! cancels an admitted operation or loses its cleanup handle.
use super::{
    Context, managed_folder_picker as picker, shared_folders as ui, shared_folders_copy as copy,
    shared_folders_upload as uploader,
};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt};
use centeral::service::{
    LinuxCompletedUploadRetirement, LinuxEmptyUploadRecovery, LinuxFolderAudience,
    LinuxFolderExport, LinuxFolderPhase, LinuxFolderProjection, LinuxFolderReview, LinuxFolderStop,
    LinuxNewFileUploadAudience, LinuxNewFileUploadCleanup, LinuxNewFileUploadReview,
    LinuxPreparedUploadRetirement, LinuxRecoveredUploadCompletion, LinuxRecoveryLedgerOwner,
    LinuxRetiredUploadStorage, LinuxUploadRecoveryAnchor, LinuxUploadRetirement,
    LinuxUploadRetirementPhase, ServiceRuntime,
};
use centeral_sdk::app_unregister::AppRegistrationBinding;
use centeral_sdk::live_folder_catalog::{ExportDescriptor, ExportState};
use centeral_sdk::live_folder_policy::{
    FolderGrant, FolderPolicy, FolderPolicyPreview, FolderPolicyPreviewRequest, FolderPolicyScope,
    FolderPolicyState, FolderPolicyTarget, FolderPrincipal, FolderRights,
};
use centeral_sdk::live_folder_request::{
    FolderRequester, RequestContext, RequestOperation, RequestStop,
};
use centeral_sdk::protocol::{
    Event, EventRecord, ResourceAccessRecord, ResourceKind, ResourceRecord, SessionOperationId,
    SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport, Target,
};
use centeral_sdk::{Client, live_folder as wire, live_folder_upload as upload};
use centeralsync_core::RootProof;
use iced_winit::accessibility::OpaqueId;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, watch},
    task::JoinHandle,
};

const APP: &str = "centeral.shared-folders";
const REQUEST_WAIT: Duration = Duration::from_secs(10);
const JOIN_POLL: Duration = Duration::from_secs(1);
const MAX_CATALOG: usize = 64;
const MAX_BREADCRUMBS: usize = 32;
const PUBLICATION_FAILURE: &str =
    "Shared-folder observation state is unavailable; the original owner is retiring.";
type Result<T> = std::result::Result<T, ui::Issue>;
type CloseJob = JoinHandle<std::result::Result<(), String>>;

#[path = "shared_folders_inspection.rs"]
mod inspection;
use inspection::InspectionOwner;

#[derive(Clone, Debug)]
pub(crate) struct AcknowledgedReviewFailure {
    pub review: OpaqueId,
    pub share: ui::ShareKey,
    pub error: String,
}
#[derive(Clone)]
struct ReviewCancellation {
    review: OpaqueId,
    share: ui::ShareKey,
    failure_presented: bool,
}
impl ReviewCancellation {
    fn matches_review(&self, current: &ui::Projection) -> bool {
        matches!(&current.screen, ui::Screen::Review(shown)
            if shown.id == self.review && shown.key == self.share
                && matches!(shown.purpose, ui::ReviewPurpose::StartSharing))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Closure {
    /// Only a bounded wait on this Controller's retained actor sets this flag.
    pub actor_running: bool,
    pub tasks_joined: bool,
    pub local_io_joined: bool,
    pub sessions_settled: bool,
    pub cleanup_pending: bool,
    /// Durable historical debt after all of this Controller's actual jobs joined.
    /// This locator is evidence only, never filesystem or upload authority.
    pub retained_recovery: Option<PathBuf>,
    pub deferred_notifications: Vec<centeral::service::FolderPendingWithdrawal>,
    pub acknowledged_review_failures: Vec<AcknowledgedReviewFailure>,
    pub errors: Vec<String>,
}
impl Closure {
    pub fn fully_closed(&self) -> bool {
        !self.actor_running
            && self.tasks_joined
            && self.local_io_joined
            && self.sessions_settled
            && !self.cleanup_pending
            && self.deferred_notifications.is_empty()
    }
    pub fn can_release_current_owner(&self) -> bool {
        !self.actor_running
            && self.tasks_joined
            && self.local_io_joined
            && self.sessions_settled
            && (!self.cleanup_pending || self.retained_recovery.is_some())
    }
}

#[derive(Clone, Copy, Debug)]
enum CleanupStage {
    Outbound,
    Copy,
    Inspection,
    InspectionPicker,
    Host,
    Ownership,
}

#[derive(Clone, Copy, Debug)]
struct CleanupFailure {
    stage: CleanupStage,
    issue: ui::Issue,
}

impl CleanupFailure {
    fn message(self) -> String {
        if matches!(self.stage, CleanupStage::InspectionPicker) {
            return "Recovery inspection is waiting for the system folder chooser. Cancel the chooser to continue closing Centeral.".into();
        }
        let operation = match self.stage {
            CleanupStage::Outbound => "New-file transfer cleanup",
            CleanupStage::Copy => "File-copy cleanup",
            CleanupStage::Inspection | CleanupStage::InspectionPicker => {
                "Recovery inspection cleanup"
            }
            CleanupStage::Host => "Shared-folder host cleanup",
            CleanupStage::Ownership => "Shared-folder ownership cleanup",
        };
        let reason = match self.issue {
            ui::Issue::Unavailable => "the operation is unavailable",
            ui::Issue::PermissionLost => "access is no longer available",
            ui::Issue::Changed | ui::Issue::RegistrationChanged => {
                "access or account state changed"
            }
            ui::Issue::Unsupported => "the required operation is unsupported",
            ui::Issue::Io => "local storage could not complete the operation",
            ui::Issue::Cancelled => "the operation was cancelled",
        };
        format!("{operation} is still pending: {reason}. Keep Centeral open.")
    }
}

#[derive(Default)]
struct Stops {
    host: Option<LinuxFolderStop>,
    inspection: Option<(OpaqueId, ui::ShareKey, LinuxFolderStop)>,
    inspection_picker: bool,
    request: Option<RequestStop>,
    copy: Option<copy::CopyStop>,
    cancellation: Option<copy::CopyCancellation>,
    copy_cancelled: bool,
    upload: Option<uploader::UploadStop>,
    upload_session: Option<(Arc<Client>, upload::Context)>,
    upload_close_started: bool,
}

impl Stops {
    fn idle_for_registration_refresh(&self) -> bool {
        self.host.is_none()
            && self.inspection.is_none()
            && !self.inspection_picker
            && self.request.is_none()
            && self.copy.is_none()
            && self.cancellation.is_none()
            && self.upload.is_none()
            && self.upload_session.is_none()
            && !self.upload_close_started
    }
}

// Equal display records do not preserve authority across registration revisions.
// The new revision can only identify a fresh owner after explicit Refresh.
fn registration_refresh_candidate(
    original: Option<&AppRegistrationBinding>,
    current: Option<&AppRegistrationBinding>,
) -> Option<AppRegistrationBinding> {
    let (original, current) = (original?, current?);
    (original.validate_for(APP).is_ok()
        && current.validate_for(APP).is_ok()
        && original.account_public_key == current.account_public_key
        && original.provider_instance == current.provider_instance
        && original.app == current.app
        && original.registration_revision != current.registration_revision)
        .then(|| current.clone())
}

#[derive(Default)]
struct CatalogFeedback {
    generation: u64,
    chooser_previous: Option<ui::CatalogState>,
}

#[cfg(test)]
type SelectedPathOutcome = (
    bool,
    std::result::Result<Option<PathBuf>, picker::ChooserFailure>,
);

pub(crate) struct Controller {
    scope: ui::Scope,
    projection: watch::Sender<ui::Projection>,
    catalog_feedback: Mutex<CatalogFeedback>,
    cleanup_failure: Mutex<Option<CleanupFailure>>,
    cancelled_access: Mutex<Option<(OpaqueId, ui::ShareKey)>>,
    cancelled_review: Mutex<Option<ReviewCancellation>>,
    cancelled_upload: Mutex<Option<(OpaqueId, ui::ShareKey)>>,
    commands: mpsc::Sender<ui::Intent>,
    stopping: AtomicBool,
    publication_failed: AtomicBool,
    admission: Mutex<()>,
    stop_signal: watch::Sender<bool>,
    stops: Mutex<Stops>,
    close_jobs: Mutex<Vec<CloseJob>>,
    actor: OnceLock<AsyncMutex<Option<JoinHandle<Closure>>>>,
    closure: Mutex<Option<Closure>>,
    registration_refresh: Mutex<Option<AppRegistrationBinding>>,
    #[cfg(test)]
    selected_paths: Mutex<Option<std::collections::VecDeque<SelectedPathOutcome>>>,
    #[cfg(test)]
    pending_inspection_selection: Mutex<Option<tokio::sync::oneshot::Receiver<Option<PathBuf>>>>,
    #[cfg(test)]
    joined_receipts: Mutex<Vec<copy::DestinationReceipt>>,
    #[cfg(test)]
    picker_trace: Mutex<PickerTrace>,
}
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct PickerTrace {
    // Resource registration, root review, OpenCopy and destination create attempts.
    pub effect_starts: [usize; 4],
    // Recorded only after exact original session-operation retirement and journal flush.
    pub retired_sessions: Vec<SessionOperationId>,
    pub admitted_sessions: Vec<SessionOperationId>,
}

impl Controller {
    pub fn attach(context: Context, runtime: ServiceRuntime) -> Arc<Self> {
        Self::attach_inner(context, runtime, None)
    }
    pub(crate) fn attach_registered(
        context: Context,
        runtime: ServiceRuntime,
        registration: AppRegistrationBinding,
    ) -> Arc<Self> {
        Self::attach_inner(context, runtime, Some(registration))
    }
    fn attach_inner(
        context: Context,
        runtime: ServiceRuntime,
        registration: Option<AppRegistrationBinding>,
    ) -> Arc<Self> {
        let scope = ui::Scope {
            controller: OpaqueId::new(),
            account_id: context.account_id.clone(),
            generation: context.generation,
        };
        let (projection, _) = watch::channel(ui::Projection {
            scope: scope.clone(),
            revision: 1,
            catalog: ui::CatalogState::Loading,
            own: Vec::new(),
            available: Vec::new(),
            addition_recovery: Vec::new(),
            pending_notifications: 0,
            choose_available: false,
            refresh_available: false,
            screen: ui::Screen::Overview,
        });
        let (commands, receiver) = mpsc::channel(8);
        let (stop_signal, _) = watch::channel(false);
        let controller = Arc::new(Self {
            scope,
            projection,
            catalog_feedback: Mutex::new(CatalogFeedback::default()),
            cleanup_failure: Mutex::new(None),
            cancelled_access: Mutex::new(None),
            cancelled_review: Mutex::new(None),
            cancelled_upload: Mutex::new(None),
            commands,
            stopping: AtomicBool::new(false),
            publication_failed: AtomicBool::new(false),
            admission: Mutex::new(()),
            stop_signal,
            stops: Mutex::new(Stops::default()),
            close_jobs: Mutex::new(Vec::new()),
            actor: OnceLock::new(),
            closure: Mutex::new(None),
            registration_refresh: Mutex::new(None),
            #[cfg(test)]
            selected_paths: Mutex::new(None),
            #[cfg(test)]
            pending_inspection_selection: Mutex::new(None),
            #[cfg(test)]
            joined_receipts: Mutex::new(Vec::new()),
            #[cfg(test)]
            picker_trace: Mutex::new(PickerTrace::default()),
        });
        // Attach owns its task before returning; the caller's Task only observes.
        let owner = controller.clone();
        controller.actor.get_or_init(|| {
            AsyncMutex::new(Some(tokio::spawn(async move {
                Actor::run(owner, context, runtime, receiver, registration).await
            })))
        });
        controller
    }
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "Used by the real Controller library fixture; binary tests share this module"
    )]
    pub(crate) fn select_owned_outcomes(
        &self,
        selections: Vec<(
            bool,
            std::result::Result<Option<PathBuf>, picker::ChooserFailure>,
        )>,
    ) {
        let mut slot = self.selected_paths.lock().expect("owned picker lock");
        assert!(slot.is_none(), "owned selections are installed once");
        *slot = Some(selections.into());
    }
    #[cfg(test)]
    pub(crate) fn owned_picker_outcomes_remaining(&self) -> usize {
        self.selected_paths
            .lock()
            .expect("owned picker lock")
            .as_ref()
            .map_or(0, |queue| queue.len())
    }
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "Used by the real Controller library fixture; binary tests share this module"
    )]
    pub(crate) fn owned_picker_trace(&self) -> PickerTrace {
        self.picker_trace
            .lock()
            .expect("owned picker trace")
            .clone()
    }
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "Used by the real Controller library fixture; binary tests share this module"
    )]
    pub(crate) fn owned_picker_cleanup_complete(&self) -> bool {
        let stops = self.stops.lock().expect("owned picker stops");
        let jobs = self.close_jobs.lock().expect("owned picker jobs");
        stops.request.is_none()
            && stops.copy.is_none()
            && stops.cancellation.is_none()
            && jobs.is_empty()
    }
    #[cfg(test)]
    fn picker_effect(&self, index: usize) {
        self.picker_trace
            .lock()
            .expect("owned picker trace")
            .effect_starts[index] += 1;
    }
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "Used by the real Controller library fixture; binary tests share this module"
    )]
    pub(crate) fn owned_joined_receipts(&self) -> Vec<copy::DestinationReceipt> {
        self.joined_receipts
            .lock()
            .expect("owned receipt lock")
            .clone()
    }
    async fn select_path(&self, folder: bool, name: &str) -> Result<Option<PathBuf>> {
        self.select_path_kind(folder, name, false).await
    }
    async fn select_path_kind(
        &self,
        folder: bool,
        name: &str,
        inspection: bool,
    ) -> Result<Option<PathBuf>> {
        #[cfg(test)]
        if inspection {
            let pending = self
                .pending_inspection_selection
                .lock()
                .map_err(unavailable)?
                .take();
            if let Some(pending) = pending {
                return pending.await.map_err(|_| ui::Issue::Io);
            }
        }
        #[cfg(test)]
        {
            let mut selections = self.selected_paths.lock().map_err(unavailable)?;
            if let Some(queue) = &mut *selections {
                let (expected_folder, path) = queue.pop_front().ok_or(ui::Issue::Changed)?;
                if expected_folder != folder {
                    return Err(ui::Issue::Changed);
                }
                return path.map_err(|_| ui::Issue::Io);
            }
        }
        let selected = if inspection {
            picker::choose_shared_recovery().await
        } else if folder {
            picker::choose_shared_folder().await
        } else {
            picker::choose_shared_copy(name).await
        };
        // The picker has already removed backend payloads. Only explicit portal
        // cancellation is Ok(None); denial/transport/response failures stay errors.
        selected.map_err(|_| ui::Issue::Io)
    }

    pub(crate) fn take_registration_refresh(&self) -> Option<AppRegistrationBinding> {
        if self.publication_failed.load(Ordering::Acquire) {
            return None;
        }
        self.registration_refresh.lock().ok()?.take()
    }
    fn request_registration_refresh(&self, registration: AppRegistrationBinding) -> Result<()> {
        let _admission = self.admission.lock().map_err(unavailable)?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Cancelled);
        }
        // The executing Refresh has left the queue. Do not discard another
        // admitted command or a close job while transferring an idle owner.
        let stops = self.stops.lock().map_err(unavailable)?;
        if self.commands.capacity() != 8
            || !stops.idle_for_registration_refresh()
            || !self.close_jobs.lock().map_err(unavailable)?.is_empty()
        {
            return Err(ui::Issue::Unavailable);
        }
        *self.registration_refresh.lock().map_err(unavailable)? = Some(registration);
        self.stopping.store(true, Ordering::Release);
        self.stop_signal.send_replace(true);
        self.publish_catalog(|p| {
            p.catalog = ui::CatalogState::Loading;
            p.choose_available = false;
            p.refresh_available = false;
        });
        if self.publication_failed.load(Ordering::Acquire) {
            Err(ui::Issue::Unavailable)
        } else {
            Ok(())
        }
    }
    pub fn scope(&self) -> ui::Scope {
        self.scope.clone()
    }
    pub fn snapshot(&self) -> ui::Projection {
        self.projection.borrow().clone()
    }
    pub async fn observe(&self, after_revision: u64) -> ui::Projection {
        let mut receiver = self.projection.subscribe();
        let mut stop = self.stop_signal.subscribe();
        loop {
            let value = receiver.borrow_and_update().clone();
            if value.revision > after_revision || self.stopping.load(Ordering::Acquire) {
                return value;
            }
            loop {
                tokio::select! {
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            return receiver.borrow().clone();
                        }
                        break;
                    }
                    changed = stop.changed() => {
                        if changed.is_err() || self.publication_failed.load(Ordering::Acquire) {
                            return receiver.borrow().clone();
                        }
                        // Ordinary Stop still publishes its disabled controls.
                        // A failed publication cannot rely on that later wake.
                    }
                }
            }
        }
    }
    fn stop_publication(&self) {
        // Called from publication while admission/feedback locks may be held.
        // Signal the original actor without recursively locking or publishing;
        // its ordinary cleanup still owns every reader, writer and Close job.
        self.publication_failed.store(true, Ordering::Release);
        self.stopping.store(true, Ordering::Release);
        self.stop_signal.send_replace(true);
    }
    fn publication_lock<'a, T>(&self, lock: &'a Mutex<T>) -> Option<MutexGuard<'a, T>> {
        match lock.lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                self.stop_publication();
                None
            }
        }
    }
    fn advance_feedback(&self, feedback: &mut CatalogFeedback) -> bool {
        let Some(next) = feedback.generation.checked_add(1) else {
            self.stop_publication();
            return false;
        };
        feedback.generation = next;
        true
    }
    fn publication_closure(&self, mut closure: Closure) -> Closure {
        if self.publication_failed.load(Ordering::Acquire)
            && !closure
                .errors
                .iter()
                .any(|error| error == PUBLICATION_FAILURE)
        {
            closure.errors.push(PUBLICATION_FAILURE.into());
        }
        closure
    }
    fn publish(&self, change: impl FnOnce(&mut ui::Projection)) {
        // Serialize cancellation admission with completion publication. A new
        // view ID must not revive actions in an editor whose Cancel is queued.
        let Some(cancelled) = self.publication_lock(&self.cancelled_access) else {
            return;
        };
        let Some(cancelled_review) = self.publication_lock(&self.cancelled_review) else {
            return;
        };
        let Some(cancelled_upload) = self.publication_lock(&self.cancelled_upload) else {
            return;
        };
        self.projection.send_modify(|view| {
            let Some(revision) = view.revision.checked_add(1) else {
                self.stop_publication();
                return;
            };
            change(view);
            if let Some(cancelled) = cancelled_review.as_ref()
                && let ui::Screen::Review(review) = &mut view.screen
                && review.id == cancelled.review && review.key == cancelled.share
                && matches!(review.purpose, ui::ReviewPurpose::StartSharing)
            {
                review.start_available = false;
                review.cancel_available = false;
                review.phase = ui::ExportPhase::Stopping;
                review.additions = Some(ui::AdditionsPreparation::Unavailable(ui::Issue::Cancelled));
                if let Some(access) = &mut review.access {
                    access.preview_available = false;
                }
            }
            if let Some((editor, key)) = cancelled.as_ref()
                && let ui::Screen::Review(review) = &mut view.screen
                && review.key == *key
                && matches!(review.purpose, ui::ReviewPurpose::ManageAccess { editor: current, .. } if current == *editor)
            {
                review.start_available = false;
                review.cancel_available = false;
                if let Some(access) = &mut review.access {
                    access.preview_available = false;
                }
                if let ui::ReviewPurpose::ManageAccess { apply_available, .. } = &mut review.purpose {
                    *apply_available = false;
                }
            }
            if let Some((id, key)) = cancelled_upload.as_ref()
                && let ui::Screen::AddFile(upload) = &mut view.screen
                && upload.id == *id && upload.key == *key
            {
                upload.choose_available = false;
                upload.add_available = false;
                upload.get_available = false;
                upload.cancel_available = false;
                upload.close_available = false;
            }
            view.revision = revision;
        });
    }
    fn settle_access_cancellation(&self, editor: OpaqueId, key: &ui::ShareKey) {
        let Some(mut cancelled) = self.publication_lock(&self.cancelled_access) else {
            return;
        };
        if cancelled
            .as_ref()
            .is_some_and(|(current, share)| *current == editor && share == key)
        {
            *cancelled = None;
        }
    }
    fn publish_catalog(&self, change: impl FnOnce(&mut ui::Projection)) {
        // Serialize provenance with the projection update, including errors from
        // dispatch outside the actor. Ordinary progress publications keep it.
        let Some(mut feedback) = self.publication_lock(&self.catalog_feedback) else {
            return;
        };
        if !self.advance_feedback(&mut feedback) {
            return;
        }
        feedback.chooser_previous = None;
        self.publish(change);
    }
    fn choose_generation(&self) -> u64 {
        match self.catalog_feedback.lock() {
            Ok(feedback) => feedback.generation,
            Err(poisoned) => {
                self.stop_publication();
                // Preserve the original generation; stopping prevents this
                // observation from admitting a chooser or later feedback.
                poisoned.into_inner().generation
            }
        }
    }
    fn fail_choose(&self, generation: u64, issue: ui::Issue) {
        let Some(mut feedback) = self.publication_lock(&self.catalog_feedback) else {
            return;
        };
        if feedback.generation != generation || self.stopping.load(Ordering::Acquire) {
            return;
        }
        if !self.advance_feedback(&mut feedback) {
            return;
        }
        self.publish(|view| {
            if matches!(view.screen, ui::Screen::Overview) {
                feedback
                    .chooser_previous
                    .get_or_insert_with(|| view.catalog.clone());
                view.catalog = ui::CatalogState::Failed(issue);
            }
        });
    }
    fn cancel_choose(&self, generation: u64) {
        let Some(mut feedback) = self.publication_lock(&self.catalog_feedback) else {
            return;
        };
        if feedback.generation != generation || self.stopping.load(Ordering::Acquire) {
            return;
        }
        if !self.advance_feedback(&mut feedback) {
            return;
        }
        self.publish(|view| {
            // Explicit chooser cancellation does not invalidate the catalogue.
            // Only this chooser's overlay can be retired; newer errors own theirs.
            if matches!(view.screen, ui::Screen::Overview)
                && let Some(previous) = feedback.chooser_previous.take()
            {
                view.catalog = previous;
            }
        });
    }
    fn restore_choose_feedback(&self) {
        let Some(mut feedback) = self.publication_lock(&self.catalog_feedback) else {
            return;
        };
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        if feedback.chooser_previous.is_some()
            && self.advance_feedback(&mut feedback)
            && let Some(previous) = feedback.chooser_previous.take()
        {
            self.publish(|view| view.catalog = previous);
        }
    }
    fn fail(&self, issue: ui::Issue) {
        let Some(mut feedback) = self.publication_lock(&self.catalog_feedback) else {
            return;
        };
        if !self.advance_feedback(&mut feedback) {
            return;
        }
        let previous = feedback.chooser_previous.take();
        self.publish(|view| {
            // A Review/Browse failure owns its screen's feedback. Remove only
            // the superseded chooser overlay before transferring that ownership.
            if !matches!(view.screen, ui::Screen::Overview)
                && let Some(previous) = previous
            {
                view.catalog = previous;
            }
            match &mut view.screen {
                ui::Screen::Browse(listing) => {
                    listing.state = ui::CatalogState::Failed(issue);
                }
                ui::Screen::Review(review) => {
                    review.phase = ui::ExportPhase::Failed(issue);
                    review.recipients = ui::AccessSummary::Unavailable(issue);
                    review.start_available = false;
                    if let ui::ReviewPurpose::InspectRecovery { report } = &mut review.purpose {
                        *report = None;
                    }
                    if review.additions.is_some() {
                        review.additions = Some(ui::AdditionsPreparation::Unavailable(issue));
                    }
                    if let ui::ReviewPurpose::ManageAccess { editor, .. } = review.purpose {
                        review.purpose = ui::ReviewPurpose::ManageAccess {
                            editor,
                            preview: None,
                            recovery: true,
                            apply_available: false,
                        };
                        review.access = None;
                    }
                }
                ui::Screen::AddFile(upload) => {
                    upload.choose_available = false;
                    upload.add_available = false;
                    if !matches!(
                        upload.phase,
                        ui::AddFilePhase::RecoveryRequired | ui::AddFilePhase::Added { .. }
                    ) {
                        upload.phase = ui::AddFilePhase::Failed(add_file_issue(issue));
                    }
                }
                ui::Screen::Overview => {
                    view.catalog = ui::CatalogState::Failed(issue);
                }
            }
        });
    }
    pub fn dispatch(self: &Arc<Self>, intent: ui::Intent) -> Result<()> {
        let _admission = self.admission.lock().map_err(unavailable)?;
        let current = self.snapshot();
        if self.stopping.load(Ordering::Acquire)
            || intent.scope != self.scope
            || !revision_admits(&current, &intent)
            || !admissible(&current, &intent.operation)
        {
            self.fail(ui::Issue::Changed);
            return Err(ui::Issue::Changed);
        }
        if matches!(intent.operation, ui::Operation::CancelCopy { .. }) {
            self.cancel_copy();
            self.publish(|p| {
                if let ui::Screen::Browse(listing) = &mut p.screen {
                    listing.back_available = false;
                    if let Some(copy) = &mut listing.copy {
                        copy.phase = ui::CopyPhase::Cancelling;
                        copy.cancel_available = false;
                    }
                }
            });
            return if self.publication_failed.load(Ordering::Acquire) {
                Err(ui::Issue::Unavailable)
            } else {
                Ok(())
            };
        }
        if let ui::Operation::CancelReview { review, share } = &intent.operation
            && matches!(&current.screen, ui::Screen::Review(shown)
                if shown.id == *review && shown.key == *share
                    && matches!(shown.purpose, ui::ReviewPurpose::InspectRecovery { .. }))
        {
            if let Some((id, key, stop)) = &self.stops.lock().map_err(unavailable)?.inspection
                && id == review
                && key == share
            {
                stop.request_stop();
            }
        } else if let ui::Operation::Stop(_) | ui::Operation::CancelReview { .. } =
            &intent.operation
            && let Some(stop) = self.stops.lock().map_err(|_| ui::Issue::Io)?.host.as_ref()
        {
            stop.request_stop();
        }
        // Reserve before acknowledging admission. No unbounded queue of stale intents.
        let permit = match self.commands.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                self.fail(ui::Issue::Unavailable);
                return Err(ui::Issue::Unavailable);
            }
        };
        // A user cancellation closes local admission immediately, independently
        // of the actor's awaited request. It never claims a remote cancellation.
        if let ui::Operation::CancelUpload { upload, share } = &intent.operation {
            *self.cancelled_upload.lock().map_err(unavailable)? = Some((*upload, share.clone()));
            if let Some(stop) = self.stops.lock().map_err(unavailable)?.upload.as_ref() {
                stop.request_stop();
            }
        }
        if matches!(intent.operation, ui::Operation::CheckAdditions(_)) {
            *self.cancelled_upload.lock().map_err(unavailable)? = None;
        }
        if matches!(intent.operation, ui::Operation::SaveCopy { .. }) {
            self.stops.lock().map_err(unavailable)?.copy_cancelled = false;
        }
        if let ui::Operation::CancelAccess { editor, share, .. } = &intent.operation {
            *self.cancelled_access.lock().map_err(unavailable)? = Some((*editor, share.clone()));
        }
        if let ui::Operation::CancelReview { review, share } = &intent.operation {
            *self.cancelled_review.lock().map_err(unavailable)? = Some(ReviewCancellation {
                review: *review,
                share: share.clone(),
                failure_presented: matches!(&current.screen, ui::Screen::Review(shown)
                    if shown.id == *review && shown.key == *share
                        && matches!(shown.phase, ui::ExportPhase::Failed(_))),
            });
        }
        self.publish(|p| inflight(p, &intent.operation));
        if self.publication_failed.load(Ordering::Acquire) {
            return Err(ui::Issue::Unavailable);
        }
        permit.send(intent);
        Ok(())
    }
    fn cancel_copy(&self) {
        let (request, cancellation) = if let Ok(mut stops) = self.stops.lock() {
            stops.copy_cancelled = true;
            if let Some(copy) = &stops.copy {
                copy.stop();
            }
            if let Some(request) = &stops.request {
                request.stop_admission();
            }
            (stops.request.clone(), stops.cancellation.clone())
        } else {
            (None, None)
        };
        if let Ok(mut jobs) = self.close_jobs.lock()
            && jobs.is_empty()
        {
            if let Some(cancellation) = cancellation {
                jobs.push(tokio::spawn(async move { cancellation.stop().await }));
            } else if let Some(request) = request {
                jobs.push(tokio::spawn(async move {
                    request
                        .close()
                        .await
                        .map_err(|_| "Original session Close was not acknowledged".into())
                }));
            }
        }
    }
    pub fn request_stop(&self) {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Ordinary retirement cancels any unconsumed Refresh handoff. The
        // bridge takes its ticket before joining the selected original owner.
        if let Ok(mut refresh) = self.registration_refresh.lock() {
            *refresh = None;
        }
        self.stopping.store(true, Ordering::Release);
        self.stop_signal.send_replace(true);
        if let Ok(stops) = self.stops.lock()
            && let Some(host) = &stops.host
        {
            host.request_stop();
        }
        if let Ok(stops) = self.stops.lock() {
            if let Some((_, _, inspection)) = &stops.inspection {
                inspection.request_stop();
            }
            if stops.inspection_picker {
                self.set_cleanup_failure(CleanupStage::InspectionPicker, ui::Issue::Cancelled);
            }
        }
        self.cancel_copy();
        self.stop_upload_session();
        // Even repeated Stop wakes an outstanding observation from a hidden pane.
        self.publish_catalog(|p| {
            p.choose_available = false;
            p.refresh_available = false;
        });
    }
    fn stop_upload_session(&self) {
        // The admission owner serializes this registration with retirement;
        // the exact Close job cannot appear after the final drain.
        if let Ok(mut stops) = self.stops.lock()
            && let Ok(mut jobs) = self.close_jobs.lock()
        {
            if let Some(stop) = &stops.upload {
                stop.request_stop();
            }
            if !stops.upload_close_started
                && let Some((client, original)) = stops.upload_session.clone()
            {
                jobs.push(tokio::spawn(async move {
                    client
                        .close_session(&original.session.id)
                        .await
                        .map_err(|_| "Original additions session Close was not acknowledged".into())
                }));
                stops.upload_close_started = true;
            }
        }
    }
    fn start_upload_work<T>(
        &self,
        id: OpaqueId,
        key: &ui::ShareKey,
        start: impl FnOnce(&mut Stops) -> Result<T>,
    ) -> Result<Option<T>> {
        let _admission = self.admission.lock().map_err(unavailable)?;
        if self.stopping.load(Ordering::Acquire)
            || self
                .cancelled_upload
                .lock()
                .map_err(unavailable)?
                .as_ref()
                .is_some_and(|(current, share)| *current == id && share == key)
        {
            return Ok(None);
        }
        let mut stops = self.stops.lock().map_err(unavailable)?;
        // No admitted Cancel/Stop can run between spawning and installing its
        // stop handle. Callers retain the returned worker through actual join.
        start(&mut stops).map(Some)
    }
    fn retire_upload_close_registration(&self) -> Result<Vec<CloseJob>> {
        let _admission = self.admission.lock().map_err(unavailable)?;
        let mut stops = self.stops.lock().map_err(unavailable)?;
        let mut jobs = self.close_jobs.lock().map_err(unavailable)?;
        stops.upload = None;
        stops.upload_session = None;
        stops.upload_close_started = false;
        Ok(std::mem::take(&mut *jobs))
    }
    async fn select_upload_source(&self) -> Result<Option<PathBuf>> {
        #[cfg(test)]
        {
            let mut selections = self.selected_paths.lock().map_err(unavailable)?;
            if let Some(queue) = &mut *selections {
                let (folder, path) = queue.pop_front().ok_or(ui::Issue::Changed)?;
                if folder {
                    return Err(ui::Issue::Changed);
                }
                return path.map_err(|_| ui::Issue::Io);
            }
        }
        picker::choose_shared_upload()
            .await
            .map_err(|_| ui::Issue::Io)
    }
    fn set_cleanup_failure(&self, stage: CleanupStage, issue: ui::Issue) {
        if let Ok(mut failure) = self.cleanup_failure.lock() {
            *failure = Some(CleanupFailure { stage, issue });
        }
    }
    fn clear_cleanup_failure(&self) {
        if let Ok(mut failure) = self.cleanup_failure.lock() {
            *failure = None;
        }
    }
    fn pending_closure(&self) -> Closure {
        let errors = match self.cleanup_failure.lock() {
            Ok(failure) => failure.map(CleanupFailure::message).into_iter().collect(),
            Err(_) => {
                vec!["Shared-folder cleanup status is unavailable. Keep Centeral open.".into()]
            }
        };
        self.publication_closure(Closure {
            actor_running: true,
            cleanup_pending: true,
            errors,
            ..Closure::default()
        })
    }
    pub async fn join(&self) -> Closure {
        self.request_stop();
        if let Some(closure) = self.closure.lock().ok().and_then(|v| v.clone()) {
            return self.publication_closure(closure);
        }
        let Some(actor) = self.actor.get() else {
            return self.publication_closure(Closure {
                cleanup_pending: true,
                errors: vec!["Original Shared folders owner is unavailable.".into()],
                ..Closure::default()
            });
        };
        let mut slot = actor.lock().await;
        let Some(original) = slot.as_mut() else {
            return self.publication_closure(Closure {
                cleanup_pending: true,
                errors: vec!["Original Shared folders owner is unavailable.".into()],
                ..Closure::default()
            });
        };
        match tokio::time::timeout(JOIN_POLL, original).await {
            Err(_) => self.pending_closure(),
            Ok(result) => {
                let closure = result.unwrap_or_else(|_| Closure {
                    cleanup_pending: true,
                    errors: vec!["Original Shared folders owner did not return its closure".into()],
                    ..Closure::default()
                });
                *slot = None;
                self.publish(|_| {});
                let closure = self.publication_closure(closure);
                if let Ok(mut saved) = self.closure.lock() {
                    *saved = Some(closure.clone());
                }
                closure
            }
        }
    }
}

fn cleanup_intent(operation: &ui::Operation) -> bool {
    matches!(
        operation,
        ui::Operation::CancelCopy { .. }
            | ui::Operation::CancelReview { .. }
            | ui::Operation::Stop(_)
            | ui::Operation::LeaveBrowser { .. }
            | ui::Operation::CancelAccess { .. }
            | ui::Operation::CancelUpload { .. }
            | ui::Operation::CloseUpload { .. }
            | ui::Operation::GetUpload { .. }
    )
}
fn revision_admits(current: &ui::Projection, intent: &ui::Intent) -> bool {
    intent.projection_revision == current.revision
        || cleanup_intent(&intent.operation)
            && intent.projection_revision > 0
            && intent.projection_revision < current.revision
}
fn admissible(p: &ui::Projection, operation: &ui::Operation) -> bool {
    match operation {
        ui::Operation::ChooseFolder => {
            p.choose_available && matches!(p.screen, ui::Screen::Overview)
        }
        ui::Operation::Refresh => p.refresh_available && matches!(p.screen, ui::Screen::Overview),
        ui::Operation::InspectRecovery(key) => inspection::admissible(p, key),
        ui::Operation::RetireEmptyRecovery { review, share } => {
            inspection::retirement_admissible(p, *review, share)
        }
        ui::Operation::CheckAdditions(key) => {
            matches!(p.screen, ui::Screen::Overview)
                && p.available
                    .iter()
                    .any(|row| row.key == *key && row.browse_available)
                && !p.addition_recovery.iter().any(|saved| saved.key == *key)
        }
        ui::Operation::Browse(key) => {
            matches!(p.screen, ui::Screen::Overview)
                && p.available
                    .iter()
                    .any(|r| r.key == *key && r.browse_available)
        }
        ui::Operation::ChooseUpload { upload, share } => matches!(&p.screen, ui::Screen::AddFile(r)
            if r.id == *upload && r.key == *share && r.choose_available && r.source.is_none()
                && matches!(r.phase, ui::AddFilePhase::Ready)),
        ui::Operation::AddFile {
            upload,
            share,
            confirmation,
        } => matches!(&p.screen, ui::Screen::AddFile(r)
            if r.id == *upload && r.key == *share && r.add_available && r.confirmation == Some(*confirmation)
                && r.directory.is_some() && r.source.is_some() && matches!(r.phase, ui::AddFilePhase::Ready)),
        ui::Operation::GetUpload { upload, share } => matches!(&p.screen, ui::Screen::AddFile(r)
            if r.id == *upload && r.key == *share && r.get_available),
        ui::Operation::CancelUpload { upload, share } => matches!(&p.screen, ui::Screen::AddFile(r)
            if r.id == *upload && r.key == *share && r.cancel_available),
        ui::Operation::CloseUpload { upload, share } => matches!(&p.screen, ui::Screen::AddFile(r)
            if r.id == *upload && r.key == *share && r.close_available),
        ui::Operation::Stop(key) => p.own.iter().any(|r| r.key == *key && r.stop_available),
        ui::Operation::ManageAccess(key) => {
            matches!(p.screen, ui::Screen::Overview)
                && p.own.iter().filter(|r| r.key == *key).count() == 1
                && p.own
                    .iter()
                    .any(|r| r.key == *key && r.manage_access_available)
        }
        ui::Operation::PreviewAccess {
            review,
            share,
            policy,
        } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && r.access.as_ref().is_some_and(|choices| choices.preview_available
                    && draft_admissible(choices, policy)))
        }
        ui::Operation::ApplyAccess {
            review,
            share,
            preview,
        } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && matches!(r.purpose, ui::ReviewPurpose::ManageAccess {
                    preview: Some(current), recovery: false, apply_available: true, .. } if current == *preview))
        }
        ui::Operation::CancelAccess {
            review,
            editor,
            share,
        } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && r.cancel_available && matches!(r.purpose, ui::ReviewPurpose::ManageAccess { editor: current, .. } if current == *editor))
        }
        ui::Operation::ReloadAccess { review, share } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && r.cancel_available && !matches!(r.phase, ui::ExportPhase::Opening)
                && matches!(r.purpose, ui::ReviewPurpose::ManageAccess { recovery: true, .. }))
        }
        ui::Operation::Start { review, share } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share && r.start_available
                && matches!(r.purpose, ui::ReviewPurpose::StartSharing)
                && matches!(r.additions, None | Some(ui::AdditionsPreparation::Available { .. })))
        }
        ui::Operation::PrepareAdditions {
            review,
            share,
            policy,
        } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && matches!(r.purpose, ui::ReviewPurpose::StartSharing)
                && matches!(r.additions, Some(ui::AdditionsPreparation::Available { prepare_available: true, .. }))
                && r.access.as_ref().is_some_and(|choices| additions_draft_admissible(choices, policy)))
        }
        ui::Operation::StartAdditions {
            review,
            share,
            confirmation,
        } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share
                && matches!(r.purpose, ui::ReviewPurpose::StartSharing)
                && matches!(&r.additions, Some(ui::AdditionsPreparation::Prepared {
                    confirmation: expected, audience, start_available: true, .. })
                    if expected == confirmation && audience.current && audience.prospective && !audience.armed))
        }
        ui::Operation::CancelReview { review, share } => {
            matches!(&p.screen, ui::Screen::Review(r) if r.id == *review && r.key == *share && r.cancel_available
                && matches!(r.purpose, ui::ReviewPurpose::StartSharing | ui::ReviewPurpose::InspectRecovery { .. }))
        }
        ui::Operation::LeaveBrowser { listing, share } => {
            matches!(&p.screen, ui::Screen::Browse(r) if r.id == *listing && r.share == *share && r.back_available)
        }
        ui::Operation::List {
            listing,
            share,
            directory,
            cursor,
        } => {
            matches!(&p.screen, ui::Screen::Browse(r) if r.id == *listing && r.share == *share && r.browse_available &&
            ((directory == &r.directory_handle && (cursor.is_none() || *cursor == r.next_cursor)) || cursor.is_none() && (r.parent.as_ref().is_some_and(|v| &v.1 == directory) || r.entries.iter().any(|e| e.directory && &e.handle == directory))))
        }
        ui::Operation::SaveCopy {
            listing,
            share,
            item,
        } => {
            matches!(&p.screen, ui::Screen::Browse(r) if r.id == *listing && r.share == *share && r.save_copy_available && !item.directory && r.entries.contains(item))
        }
        ui::Operation::CancelCopy {
            listing,
            share,
            copy,
        } => {
            matches!(&p.screen, ui::Screen::Browse(r) if r.id == *listing && r.share == *share && r.copy.as_ref().is_some_and(|c| c.id == *copy && c.cancel_available))
        }
    }
}
fn inflight(p: &mut ui::Projection, operation: &ui::Operation) {
    p.choose_available = false;
    p.refresh_available = false;
    for own in &mut p.own {
        own.manage_access_available = false;
        if matches!(operation, ui::Operation::Stop(key) if *key == own.key) {
            own.stop_available = false;
            own.phase = ui::ExportPhase::Stopping;
        }
    }
    if let ui::Operation::CheckAdditions(key) = operation
        && let Some(row) = p.available.iter().find(|row| row.key == *key)
    {
        p.screen = ui::Screen::AddFile(ui::AddFile {
            id: OpaqueId::new(),
            key: key.clone(),
            name: row.name.clone(),
            device_name: row.device_name.clone(),
            directory: None,
            source: None,
            confirmation: None,
            max_file_bytes: 0,
            phase: ui::AddFilePhase::Checking,
            choose_available: false,
            add_available: false,
            get_available: false,
            cancel_available: true,
            close_available: false,
            cleanup_pending: true,
        });
    }
    if let ui::Screen::AddFile(r) = &mut p.screen {
        r.choose_available = false;
        r.add_available = false;
        r.get_available = false;
        r.close_available = false;
        match operation {
            ui::Operation::ChooseUpload { .. } => r.phase = ui::AddFilePhase::Choosing,
            ui::Operation::AddFile { .. } => {
                r.phase = ui::AddFilePhase::Sending {
                    bytes: 0,
                    total: r.source.as_ref().map_or(0, |s| s.size),
                };
                r.cleanup_pending = true;
            }
            ui::Operation::GetUpload { .. } => {
                r.phase = ui::AddFilePhase::Verifying;
                r.cleanup_pending = true;
            }
            ui::Operation::CancelUpload { .. } | ui::Operation::CloseUpload { .. } => {
                r.phase = ui::AddFilePhase::Cancelling;
                r.cancel_available = false;
                r.cleanup_pending = true;
            }
            _ => {}
        }
    }
    if let ui::Screen::Browse(r) = &mut p.screen {
        r.refresh_available = false;
        r.browse_available = false;
        r.save_copy_available = false;
        r.back_available = false;
        if let ui::Operation::SaveCopy { item, .. } = operation {
            r.copy = Some(ui::CopyPresentation {
                id: OpaqueId::new(),
                file_name: item.name.clone(),
                phase: ui::CopyPhase::ChoosingDestination,
                cleanup_pending: true,
                cancel_available: true,
            });
        }
    }
    if let ui::Screen::Review(r) = &mut p.screen {
        r.start_available = false;
        if let Some(access) = &mut r.access {
            access.preview_available = false;
        }
        if let ui::ReviewPurpose::ManageAccess {
            apply_available, ..
        } = &mut r.purpose
        {
            *apply_available = false;
        }
        if matches!(
            operation,
            ui::Operation::PreviewAccess { .. }
                | ui::Operation::ApplyAccess { .. }
                | ui::Operation::ReloadAccess { .. }
                | ui::Operation::PrepareAdditions { .. }
                | ui::Operation::StartAdditions { .. }
        ) {
            r.phase = ui::ExportPhase::Opening;
        }
        if matches!(operation, ui::Operation::PrepareAdditions { .. })
            && let Some(ui::AdditionsPreparation::Available {
                policy_revision, ..
            }) = r.additions.as_ref()
        {
            r.additions = Some(ui::AdditionsPreparation::Preparing {
                policy_revision: *policy_revision,
            });
        } else if let Some(ui::AdditionsPreparation::Prepared {
            start_available, ..
        }) = &mut r.additions
        {
            *start_available = false;
        }
        if matches!(operation, ui::Operation::RetireEmptyRecovery { .. }) {
            if let ui::ReviewPurpose::InspectRecovery {
                report: Some(report),
            } = &mut r.purpose
            {
                report.empty_cleanup = Some(ui::EmptyRecoveryState::Retiring);
            }
            r.phase = ui::ExportPhase::Opening;
        }
        if matches!(operation, ui::Operation::CancelAccess { .. }) {
            r.cancel_available = false;
        }
        if matches!(operation, ui::Operation::CancelReview { .. })
            && matches!(r.purpose, ui::ReviewPurpose::InspectRecovery { .. })
        {
            r.cancel_available = false;
            r.phase = ui::ExportPhase::Stopping;
        }
    }
}

/// A routing hint paired with fresh resource access; it still cannot authorize
/// opening a filesystem. The actual session peer and host Begin fence decide.
#[derive(Clone)]
struct AvailableHandle {
    resource: ResourceRecord,
    descriptor: ExportDescriptor,
    access: ResourceAccessRecord,
}
impl AvailableHandle {
    fn key(&self) -> ui::ShareKey {
        ui::ShareKey {
            export_id: self.descriptor.export_id.clone(),
            revision: self.descriptor.export_revision,
            account_id: self.descriptor.host_account.clone(),
            device_id: self.descriptor.host_device.clone(),
            app_id: self.resource.key.app_id.clone(),
            resource: self.resource.key.clone(),
            public_key: self.resource.public_key.clone(),
        }
    }
    fn validate(&self) -> Result<()> {
        self.descriptor.validate().map_err(|_| ui::Issue::Changed)?;
        if self.descriptor.state != ExportState::Active
            || self.resource.key.app_id != APP
            || self.access.key != self.resource.key
            || self.access.public_key != self.resource.public_key
            || self.descriptor.resource_public_key != self.resource.public_key
            || !self.access.can_read
        {
            return Err(ui::Issue::PermissionLost);
        }
        Ok(())
    }
}
struct Browser {
    handle: AvailableHandle,
    requester: FolderRequester,
    parents: Vec<(String, String)>,
}
struct AccessOwner {
    editor: OpaqueId,
    review: OpaqueId,
    key: ui::ShareKey,
    current: FolderPolicyState,
    preview: Option<(OpaqueId, FolderPolicyPreview)>,
}
struct PreparedAdditions {
    confirmation: OpaqueId,
    key: ui::ShareKey,
    reviewed: LinuxNewFileUploadReview,
}
struct OutboundOwner {
    id: OpaqueId,
    key: ui::ShareKey,
    requester: Option<upload::UploadRequester>,
    context: upload::Context,
    operation: SessionOperationId,
    directory: String,
    max_file_bytes: u64,
    profile: upload::UploadProfile,
    source: Option<uploader::CapturedSource>,
    confirmation: Option<OpaqueId>,
    intent: Option<upload::Intent>,
    expected_operation: Option<u64>,
    last_receipt: Option<upload::Receipt>,
    known_not_admitted: bool,
}
struct Actor {
    controller: Arc<Controller>,
    context: Context,
    runtime: ServiceRuntime,
    client: Arc<Client>,
    registration: Option<AppRegistrationBinding>,
    ledger: Option<Ledger>,
    available: Vec<AvailableHandle>,
    review: Option<LinuxFolderReview>,
    inspection: Option<InspectionOwner>,
    export: Option<LinuxFolderExport>,
    host_stop: Option<LinuxFolderStop>,
    host_stopped: bool,
    review_audience: Option<LinuxFolderAudience>,
    access_review: Option<AccessOwner>,
    additions: Option<PreparedAdditions>,
    cold_upload_recovery: bool,
    browser: Option<Browser>,
    outbound: Option<OutboundOwner>,
    source_worker: Option<uploader::SourceWorker>,
    upload_worker: Option<uploader::UploadWorker>,
    outbound_retained: bool,
    local_source_retained: bool,
    worker: Option<copy::CopyWorker>,
    outcome: Option<copy::CopyOutcome>,
    copy_path: Option<PathBuf>,
    picker_failure: Option<ui::Issue>,
    destination_cleaned: bool,
    destination_cleanup_failed: bool,
    ownership_uncertain: bool,
    deferred_notifications: Vec<centeral::service::FolderPendingWithdrawal>,
    acknowledged_review_failures: Vec<AcknowledgedReviewFailure>,
    errors: Vec<String>,
}
impl Actor {
    async fn run(
        controller: Arc<Controller>,
        context: Context,
        runtime: ServiceRuntime,
        mut receiver: mpsc::Receiver<ui::Intent>,
        expected_registration: Option<AppRegistrationBinding>,
    ) -> Closure {
        let client = match Client::from_pinned_endpoint(APP, context.endpoint.clone()) {
            Ok(client) => client,
            Err(_) => {
                controller.fail(ui::Issue::Unavailable);
                return Closure {
                    tasks_joined: true,
                    local_io_joined: true,
                    sessions_settled: true,
                    ..Closure::default()
                };
            }
        };
        let mut actor = Self {
            controller: controller.clone(),
            context,
            runtime,
            client: Arc::new(client),
            registration: None,
            ledger: None,
            available: Vec::new(),
            review: None,
            inspection: None,
            export: None,
            host_stop: None,
            host_stopped: false,
            review_audience: None,
            access_review: None,
            additions: None,
            cold_upload_recovery: false,
            browser: None,
            outbound: None,
            source_worker: None,
            upload_worker: None,
            outbound_retained: false,
            local_source_retained: false,
            worker: None,
            outcome: None,
            copy_path: None,
            picker_failure: None,
            destination_cleaned: false,
            destination_cleanup_failed: false,
            ownership_uncertain: false,
            deferred_notifications: Vec::new(),
            acknowledged_review_failures: Vec::new(),
            errors: Vec::new(),
        };
        let mut stop = controller.stop_signal.subscribe();
        if let Err(issue) = actor.attach(expected_registration.as_ref()).await {
            controller.fail(issue);
        }
        while !controller.stopping.load(Ordering::Acquire) {
            tokio::select! {
                _ = stop.changed() => {},
                _ = tokio::time::sleep(Duration::from_millis(100)), if actor.cancelled() => {
                    let _ = actor.drain_copy().await; actor.restore_availability();
                },
                intent = receiver.recv() => {
                    let Some(intent) = intent else { break; };
                    let requested = matches!(intent.operation, ui::Operation::Browse(_) | ui::Operation::List { .. });
                    if let Err(issue) = actor.execute(intent.operation).await {
                        actor.present_operation_failure(issue);
                        if requested {
                            if actor.settle_session().await.is_err() { controller.fail(ui::Issue::Unavailable); }
                            else { actor.browser = None; }
                        }
                        if matches!(controller.snapshot().screen, ui::Screen::Browse(ref r) if r.copy.as_ref().is_some_and(|c| c.cleanup_pending)) {
                            controller.cancel_copy(); let _ = actor.drain_copy().await;
                        }
                    }
                    actor.restore_availability();
                }
            }
        }
        // A timeout in the public join polls this retained task; it never drops it.
        loop {
            if actor.cleanup().await {
                break;
            }
            controller.publish(|_| {});
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let retained_recovery =
            (actor.cold_upload_recovery || actor.outbound_retained || actor.local_source_retained)
                .then(|| {
                    actor
                        .context
                        .config_dir
                        .join("shared-folders-requester")
                        .join("operations.json")
                });
        if let Some(record) = &retained_recovery {
            actor.errors.push(format!(
                "Historical additions recovery retained at {}",
                record.display()
            ));
        }
        // These three joins describe this Controller's real owners only. The
        // earlier process's unobserved staging remains separate durable debt.
        Closure {
            actor_running: false,
            tasks_joined: true,
            local_io_joined: true,
            sessions_settled: true,
            cleanup_pending: actor.cold_upload_recovery
                || actor.outbound_retained
                || actor.local_source_retained,
            retained_recovery,
            deferred_notifications: actor.deferred_notifications,
            acknowledged_review_failures: actor.acknowledged_review_failures,
            errors: actor.errors,
        }
    }
    async fn attach(
        &mut self,
        expected_registration: Option<&AppRegistrationBinding>,
    ) -> Result<()> {
        if expected_registration.is_none() {
            self.client
                .register_app(
                    "Shared folders",
                    vec![wire::PROTOCOL.into(), upload::PROTOCOL.into()],
                )
                .await
                .map_err(unavailable)?;
        }
        // Refresh recovery only reads a still-approved registration. It must
        // never recreate an absent app or overwrite a changed AppRecord.
        let registration = self
            .client
            .app_registration_binding()
            .await
            .map_err(unavailable)?
            .ok_or(ui::Issue::Unavailable)?;
        if registration.account_public_key != self.context.account_id
            || expected_registration.is_some_and(|expected| expected != &registration)
        {
            return Err(ui::Issue::Changed);
        }
        registration.validate_for(APP).map_err(unavailable)?;
        self.registration = Some(registration);
        let path = self.context.config_dir.join("shared-folders-requester");
        let account = self.context.account_id.clone();
        self.ledger = Some(
            tokio::task::spawn_blocking(move || Ledger::open(&path, &account))
                .await
                .map_err(unavailable)?
                .map_err(unavailable)?,
        );
        if let Some(ledger) = self.ledger.as_ref()
            && ledger.cold_upload_pending()
            && let Some(saved) = ledger.state.host_upload.as_ref()
        {
            // A saved locator is only recovery evidence. Never reconstruct a
            // write-capable root or a replacement original owner from it.
            self.cold_upload_recovery = true;
            let row = saved.recovery_row();
            self.controller.publish(|p| p.own = vec![row]);
        }
        self.publish_outbound_recovery();
        self.settle_session().await?;
        if self
            .ledger
            .as_ref()
            .is_some_and(|l| l.state.destination.is_some())
        {
            self.destination_cleanup_failed = true;
            self.errors
                .push("Retained destination recovery requires its original journal".into());
            return Err(ui::Issue::Io);
        }
        self.refresh().await
    }
    async fn check_context(&self) -> Result<()> {
        if self.controller.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Cancelled);
        }
        let current = self
            .client
            .app_registration_binding()
            .await
            .map_err(unavailable)?;
        if current != self.registration {
            return Err(
                if registration_refresh_candidate(self.registration.as_ref(), current.as_ref())
                    .is_some()
                    && self.idle_for_registration_refresh()
                {
                    ui::Issue::RegistrationChanged
                } else {
                    ui::Issue::Changed
                },
            );
        }
        Ok(())
    }
    fn idle_for_registration_refresh(&self) -> bool {
        matches!(self.controller.snapshot().screen, ui::Screen::Overview)
            && self.review.is_none()
            && self.inspection.is_none()
            && self.export.is_none()
            && self.host_stop.is_none()
            && self.review_audience.is_none()
            && self.access_review.is_none()
            && self.additions.is_none()
            && self.browser.is_none()
            && self.worker.is_none()
            && self.outcome.is_none()
            && self.copy_path.is_none()
            && self.outbound.is_none()
            && self.source_worker.is_none()
            && self.upload_worker.is_none()
            && !self.cold_upload_recovery
            && !self.outbound_retained
            && !self.local_source_retained
            && !self.destination_cleanup_failed
            && !self.ownership_uncertain
            && self.errors.is_empty()
            && self
                .ledger
                .as_ref()
                .is_some_and(|ledger| ledger.idle_for_registration_refresh())
    }
    async fn refresh_or_reacquire(&mut self) -> Result<()> {
        if self.controller.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Cancelled);
        }
        let current = self
            .client
            .app_registration_binding()
            .await
            .map_err(unavailable)?;
        if current == self.registration {
            return self.refresh().await;
        }
        let candidate =
            registration_refresh_candidate(self.registration.as_ref(), current.as_ref())
                .ok_or(ui::Issue::Changed)?;
        if !self.idle_for_registration_refresh() {
            return Err(ui::Issue::Changed);
        }
        // Never replace this actor's binding. Its own loop now closes, and a
        // distinct owner may be acquired only after the bridge observes joins.
        self.controller.request_registration_refresh(candidate)
    }
    async fn refresh(&mut self) -> Result<()> {
        self.check_context().await?;
        // Explicit Refresh retries only local empty-stage cleanup, never an upload.
        self.cleanup_local_sources();
        self.refresh_notification_projection().await?;
        let entries = self.client.folder_exports().await.map_err(unavailable)?;
        let devices = self.client.devices().await.map_err(unavailable)?;
        let mut handles = Vec::new();
        for entry in entries {
            entry.validate().map_err(|_| ui::Issue::Changed)?;
            let resource = entry.resource;
            let descriptor = entry.descriptor;
            if resource.key.app_id != APP || descriptor.state != ExportState::Active {
                continue;
            }
            if descriptor.host_account == self.context.account_id
                && !devices
                    .iter()
                    .any(|d| d.id == descriptor.host_device && !d.revoked && !d.current)
            {
                continue;
            }
            let access = self
                .client
                .resource_access(&resource.key.resource_id, &resource.public_key)
                .await
                .map_err(unavailable)?;
            let handle = AvailableHandle {
                resource,
                descriptor,
                access,
            };
            if handle.validate().is_ok() {
                handles.push(handle);
            }
            if handles.len() >= MAX_CATALOG {
                break;
            }
        }
        self.check_context().await?;
        self.available = handles;
        self.controller.publish_catalog(|p| {
            p.catalog = ui::CatalogState::Ready;
            p.available = self
                .available
                .iter()
                .map(|h| ui::AvailableShare {
                    key: h.key(),
                    name: h.resource.display_name.clone(),
                    device_name: devices
                        .iter()
                        .find(|d| d.id == h.descriptor.host_device)
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| "Shared device".into()),
                    issue: None,
                    browse_available: true,
                })
                .collect();
        });
        self.refresh_host_projection().await?;
        self.restore_availability();
        Ok(())
    }
    fn restore_availability(&self) {
        let open = !self.controller.stopping.load(Ordering::Acquire)
            && self.registration.is_some()
            && self.ledger.is_some()
            && !self.destination_cleanup_failed;
        let pending = self.ledger.as_ref().is_some_and(|l| l.state.pending);
        self.controller.publish(|p| {
            p.choose_available = open
                && !pending
                && !self.cold_upload_recovery
                && host_review_available(
                    self.review.is_some(),
                    self.export.is_some(),
                    self.host_stop.is_some(),
                    self.host_stopped,
                )
                && matches!(p.screen, ui::Screen::Overview);
            p.refresh_available = open && !pending && matches!(p.screen, ui::Screen::Overview);
            for row in &mut p.available {
                row.browse_available = open && !pending;
            }
            for row in &mut p.own {
                row.manage_access_available = open
                    && !pending
                    && !self.host_stopped
                    && self.export.is_some()
                    && matches!(row.phase, ui::ExportPhase::Sharing)
                    && matches!(row.recipients, ui::AccessSummary::Current(_))
                    && matches!(p.screen, ui::Screen::Overview);
            }
            if let ui::Screen::Browse(r) = &mut p.screen {
                let settled =
                    self.worker.is_none() && !r.copy.as_ref().is_some_and(|c| c.cleanup_pending);
                r.back_available = settled;
                r.refresh_available = open && settled && self.browser.is_some();
                r.browse_available = r.refresh_available;
                r.save_copy_available = r.refresh_available && r.copy.is_none();
            }
        });
    }
    async fn execute(&mut self, operation: ui::Operation) -> Result<()> {
        if matches!(operation, ui::Operation::Refresh) {
            return self.refresh_or_reacquire().await;
        }
        // Original cleanup remains admissible after read permission or current
        // registration is gone; its retained handles still enforce identity.
        if !cleanup_intent(&operation) {
            self.check_context().await?;
        }
        match operation {
            ui::Operation::Refresh => self.refresh().await,
            ui::Operation::ChooseFolder => self.choose_folder().await,
            ui::Operation::InspectRecovery(key) => self.inspect_saved_recovery(key).await,
            ui::Operation::RetireEmptyRecovery { review, share } => {
                self.retire_empty_recovery(review, share).await
            }
            ui::Operation::ManageAccess(key) => {
                let result = self.open_access(key.clone(), OpaqueId::new()).await;
                if let Err(issue) = result {
                    self.controller.publish(|p| {
                        for row in &mut p.own {
                            if row.key == key {
                                row.recipients = ui::AccessSummary::Unavailable(issue);
                                row.manage_access_available = false;
                            }
                        }
                    });
                }
                result
            }
            ui::Operation::PreviewAccess {
                review,
                share,
                policy,
            } => self.preview_access(review, share, policy).await,
            ui::Operation::ApplyAccess {
                review,
                share,
                preview,
            } => self.apply_access(review, share, preview).await,
            ui::Operation::ReloadAccess { review, share } => {
                self.reload_access(review, share).await
            }
            ui::Operation::CancelAccess { editor, share, .. } => self.cancel_access(editor, share),
            ui::Operation::PrepareAdditions {
                review,
                share,
                policy,
            } => self.prepare_additions(review, share, policy).await,
            ui::Operation::StartAdditions {
                review,
                share,
                confirmation,
            } => self.start_additions(review, share, confirmation).await,
            ui::Operation::Start { .. } => self.start_host(None).await,
            ui::Operation::Stop(_) => self.close_host().await,
            ui::Operation::CancelReview { review, share } => {
                if matches!(&self.controller.snapshot().screen, ui::Screen::Review(shown)
                    if shown.id == review && shown.key == share
                        && matches!(shown.purpose, ui::ReviewPurpose::InspectRecovery { .. }))
                {
                    return self.close_inspection(Some((review, &share))).await;
                }
                let admitted = self
                    .controller
                    .cancelled_review
                    .lock()
                    .map_err(unavailable)?
                    .as_ref()
                    .filter(|cancelled| {
                        cancelled.review == review
                            && cancelled.share == share
                            && cancelled.failure_presented
                    })
                    .cloned();
                self.close_host_after_review_cancel(admitted).await
            }
            ui::Operation::Browse(key) => self.browse(key).await,
            ui::Operation::CheckAdditions(key) => self.check_additions(key).await,
            ui::Operation::ChooseUpload { upload, share } => {
                self.choose_upload(upload, share).await
            }
            ui::Operation::AddFile {
                upload,
                share,
                confirmation,
            } => self.add_file(upload, share, confirmation).await,
            ui::Operation::GetUpload { upload, share } => {
                self.get_upload(upload, share, false).await
            }
            ui::Operation::CancelUpload { upload, share } => {
                self.cancel_upload(upload, share).await
            }
            ui::Operation::CloseUpload { upload, share } => self.close_upload(upload, share).await,
            ui::Operation::List {
                directory, cursor, ..
            } => self.list(directory, cursor).await,
            ui::Operation::LeaveBrowser { .. } => {
                if self.worker.is_some()
                    || matches!(&self.controller.snapshot().screen, ui::Screen::Browse(r) if r.copy.as_ref().is_some_and(|c| c.cleanup_pending))
                {
                    return Err(ui::Issue::Unavailable);
                }
                self.settle_session().await?;
                self.join_close_jobs().await?;
                self.browser = None;
                self.outcome = None;
                self.copy_path = None;
                self.destination_cleaned = false;
                self.controller
                    .stops
                    .lock()
                    .map_err(unavailable)?
                    .copy_cancelled = false;
                self.controller.publish(|p| p.screen = ui::Screen::Overview);
                Ok(())
            }
            ui::Operation::SaveCopy { item, .. } => self.save_copy(item).await,
            ui::Operation::CancelCopy { .. } => Err(ui::Issue::Changed),
        }
    }
    async fn choose_folder(&mut self) -> Result<()> {
        if !host_review_available(
            self.review.is_some(),
            self.export.is_some(),
            self.host_stop.is_some(),
            self.host_stopped,
        ) {
            return Err(ui::Issue::Unavailable);
        }
        let generation = self.controller.choose_generation();
        if self.controller.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Unavailable);
        }
        let selection = self.controller.select_path(true, "").await;
        self.check_context().await?;
        let selection = match selection {
            Ok(Some(selection)) => selection,
            Ok(None) => {
                self.controller.cancel_choose(generation);
                return Ok(());
            }
            Err(issue) => {
                self.controller.fail_choose(generation, issue);
                return Ok(());
            }
        };
        let resource = if let Some(existing) = self
            .client
            .list_resources()
            .await
            .map_err(unavailable)?
            .into_iter()
            .find(|r| r.key.app_id == APP && r.key.resource_id == "shared-folder")
        {
            existing
        } else {
            #[cfg(test)]
            self.controller.picker_effect(0);
            self.client
                .register_resource(
                    "shared-folder",
                    "Shared folder",
                    ResourceKind::Hyperdrive,
                    BTreeMap::new(),
                )
                .await
                .map_err(unavailable)?
        };
        if resource.kind != ResourceKind::Hyperdrive {
            return Err(ui::Issue::Changed);
        }
        let access = self
            .client
            .resource_access(&resource.key.resource_id, &resource.public_key)
            .await
            .map_err(unavailable)?;
        if !access.can_write
            || !access.grants.iter().any(|g| {
                matches!(
                    g,
                    centeral_sdk::protocol::ResourceAccessGrant::LocalOwner { .. }
                )
            })
        {
            return Err(ui::Issue::PermissionLost);
        }
        #[cfg(test)]
        self.controller.picker_effect(1);
        let review = if let Some(original) = &mut self.export {
            if !self.host_stopped {
                return Err(ui::Issue::Unavailable);
            }
            original
                .review_again(selection.clone())
                .await
                .map_err(unavailable)?
        } else {
            self.runtime
                .review_linux_folder(
                    APP.into(),
                    resource.key.clone(),
                    resource.public_key.clone(),
                    selection.clone(),
                )
                .await
                .map_err(unavailable)?
        };
        let stop = review.stop_handle();
        self.controller.stops.lock().map_err(unavailable)?.host = Some(stop.clone());
        self.host_stop = Some(stop);
        self.host_stopped = false;
        self.review_audience = None;
        self.additions = None;
        self.review = Some(review);
        let retained = self.review.as_ref().ok_or(ui::Issue::Unavailable)?;
        if retained.provider_instance()
            != self
                .registration
                .as_ref()
                .ok_or(ui::Issue::Unavailable)?
                .provider_instance
        {
            let _ = self.close_host().await;
            return Err(ui::Issue::Changed);
        }
        let opening = retained.projection().map_err(unavailable)?;
        if opening.context.account != self.context.account_id
            || opening.context.resource != resource.key
            || opening.context.public_key != resource.public_key
        {
            let _ = self.close_host().await;
            return Err(ui::Issue::Changed);
        }
        let review_id = OpaqueId::new();
        self.controller.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id: review_id,
                key: host_key(&opening.context),
                name: "Shared folder".into(),
                local_path: opening.selected_path.display().to_string(),
                recipients: ui::AccessSummary::Checking,
                purpose: ui::ReviewPurpose::StartSharing,
                access: None,
                additions: None,
                phase: ui::ExportPhase::Opening,
                start_available: false,
                cancel_available: true,
            })
        });
        let observed = self
            .review
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .ready()
            .await
            .map_err(unavailable)?;
        self.check_context().await?;
        let recipients = audience_summary(&observed)?;
        if !matches!(recipients, ui::AccessSummary::Current(_)) {
            return Err(ui::Issue::Changed);
        }
        self.review_audience = Some(observed.audience.clone());
        let access = access_choices(
            observed
                .audience
                .policy
                .as_ref()
                .ok_or(ui::Issue::Changed)?,
        )?;
        let start_available = initial_start_available(&observed);
        let additions = Some(ui::AdditionsPreparation::Available {
            policy_revision: observed
                .audience
                .policy
                .as_ref()
                .ok_or(ui::Issue::Changed)?
                .revision,
            prepare_available: start_available,
        });
        self.controller.restore_choose_feedback();
        self.controller.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id: review_id,
                key: host_key(&observed.context),
                name: "Shared folder".into(),
                local_path: observed.selected_path.display().to_string(),
                recipients,
                purpose: ui::ReviewPurpose::StartSharing,
                access: Some(access),
                additions,
                phase: ui::ExportPhase::Ready,
                start_available,
                cancel_available: true,
            })
        });
        Ok(())
    }
    async fn prepare_additions(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
        policy: FolderPolicy,
    ) -> Result<()> {
        let ui::Screen::Review(shown) = self.controller.snapshot().screen else {
            return Err(ui::Issue::Changed);
        };
        if shown.id != id
            || shown.key != key
            || !matches!(shown.purpose, ui::ReviewPurpose::StartSharing)
            || self.additions.is_some()
            || self
                .ledger
                .as_ref()
                .is_some_and(|ledger| ledger.upload_pending())
            || !shown
                .access
                .as_ref()
                .is_some_and(|choices| additions_draft_admissible(choices, &policy))
        {
            return Err(ui::Issue::Changed);
        }
        let original = self.review.as_ref().ok_or(ui::Issue::Changed)?;
        let before = original.ready().await.map_err(unavailable)?;
        self.check_context().await?;
        if host_key(&before.context) != key
            || self.review_audience.as_ref() != Some(&before.audience)
        {
            return Err(ui::Issue::Changed);
        }
        self.ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .begin_upload(
                before.audience.policy.as_ref().ok_or(ui::Issue::Changed)?,
                &before.selected_path,
            )
            .map_err(unavailable)?;
        let reviewed = self
            .review
            .as_mut()
            .ok_or(ui::Issue::Changed)?
            .prepare_new_file_uploads_with_recovery(
                policy.clone(),
                &self.ledger.as_ref().ok_or(ui::Issue::Unavailable)?.owner,
            )
            .await
            .map_err(unavailable)?;
        self.check_context().await?;
        let observed = self
            .review
            .as_ref()
            .ok_or(ui::Issue::Changed)?
            .ready()
            .await
            .map_err(unavailable)?;
        if host_key(&observed.context) != key
            || observed.audience.policy.as_ref() != Some(&reviewed.audience.policy)
            || !reviewed.new_file_only
            || !reviewed.audience.prospective
            || reviewed.audience.policy.policy.as_ref() != Some(&policy)
            || self
                .controller
                .cancelled_review
                .lock()
                .map_err(unavailable)?
                .as_ref()
                .is_some_and(|cancelled| cancelled.share == key)
        {
            return Err(ui::Issue::Changed);
        }
        let audience = additions_summary(&reviewed.audience, &key, &reviewed, false)?;
        let recipients = audience_summary(&observed)?;
        let access = access_choices(&reviewed.audience.policy)?;
        self.ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .prepared_upload(&reviewed)
            .map_err(unavailable)?;
        let confirmation = OpaqueId::new();
        self.additions = Some(PreparedAdditions {
            confirmation,
            key: key.clone(),
            reviewed,
        });
        self.review_audience = Some(observed.audience.clone());
        self.controller.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id,
                key,
                name: shown.name,
                local_path: shown.local_path,
                recipients,
                purpose: ui::ReviewPurpose::StartSharing,
                access: Some(access),
                additions: Some(ui::AdditionsPreparation::Prepared {
                    confirmation,
                    policy,
                    audience: Box::new(audience),
                    start_available: true,
                }),
                phase: ui::ExportPhase::Ready,
                start_available: false,
                cancel_available: true,
            })
        });
        Ok(())
    }
    async fn start_additions(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
        confirmation: OpaqueId,
    ) -> Result<()> {
        let ui::Screen::Review(shown) = self.controller.snapshot().screen else {
            return Err(ui::Issue::Changed);
        };
        if shown.id != id
            || shown.key != key
            || !self.additions.as_ref().is_some_and(|prepared| {
                prepared.confirmation == confirmation && prepared.key == key
            })
        {
            return Err(ui::Issue::Changed);
        }
        self.start_host(Some(confirmation)).await
    }
    async fn fill_additions_row(&self, row: &mut ui::OwnShare) -> Result<()> {
        let Some(prepared) = &self.additions else {
            return Ok(());
        };
        if row.key != prepared.key {
            return Err(ui::Issue::Changed);
        }
        let Some(export) = &self.export else {
            return Ok(());
        };
        match export.new_file_upload_audience().await {
            Ok(Some(audience)) if !audience.prospective => {
                row.additions = Some(additions_summary(
                    &audience,
                    &row.key,
                    &prepared.reviewed,
                    true,
                )?);
            }
            Ok(None) => {
                row.additions = None;
            }
            _ => {
                row.additions = None;
                return Err(ui::Issue::Changed);
            }
        }
        Ok(())
    }
    async fn start_host(&mut self, confirmation: Option<OpaqueId>) -> Result<()> {
        match (confirmation, self.additions.as_ref()) {
            (None, None)
                if !self
                    .ledger
                    .as_ref()
                    .is_some_and(|ledger| ledger.upload_pending()) => {}
            (Some(id), Some(prepared)) if prepared.confirmation == id => {
                let current = self
                    .review
                    .as_ref()
                    .ok_or(ui::Issue::Changed)?
                    .new_file_upload_review()
                    .await
                    .map_err(unavailable)?
                    .ok_or(ui::Issue::Changed)?;
                self.check_context().await?;
                if current != prepared.reviewed || !current.audience.prospective {
                    return Err(ui::Issue::Changed);
                }
            }
            _ => return Err(ui::Issue::Changed),
        }
        let retained = self.review.as_ref().ok_or(ui::Issue::Changed)?;
        if retained.provider_instance()
            != self
                .registration
                .as_ref()
                .ok_or(ui::Issue::Unavailable)?
                .provider_instance
        {
            return Err(ui::Issue::Changed);
        }
        // The displayed snapshot must still be the exact review. The host also
        // compares it under its final approval lock, before publishing access.
        let observed = retained.ready().await.map_err(unavailable)?;
        self.check_context().await?;
        if self.review_audience.as_ref() != Some(&observed.audience) {
            return Err(ui::Issue::Changed);
        }
        if !matches!(audience_summary(&observed)?, ui::AccessSummary::Current(_)) {
            return Err(ui::Issue::Changed);
        }
        if !initial_start_available(&observed) {
            return Err(ui::Issue::Changed);
        }
        let export = self
            .review
            .as_mut()
            .ok_or(ui::Issue::Changed)?
            .start_retained()
            .await
            .map_err(unavailable)?;
        self.export = Some(export);
        self.review = None;
        self.review_audience = None;
        self.host_stopped = false;
        self.check_context().await?;
        let observed = self
            .export
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .projection()
            .await
            .map_err(unavailable)?;
        self.check_context().await?;
        let mut row = host_row(&observed)?;
        self.fill_additions_row(&mut row).await?;
        self.controller.publish(|p| {
            p.screen = ui::Screen::Overview;
            p.own = vec![row];
        });
        Ok(())
    }
    async fn close_host(&mut self) -> Result<()> {
        self.close_host_after_review_cancel(None).await
    }
    async fn close_host_after_review_cancel(
        &mut self,
        admitted: Option<ReviewCancellation>,
    ) -> Result<()> {
        self.access_review = None;
        let Some(stop) = self.host_stop.clone() else {
            return Ok(());
        };
        let acknowledgement = admitted.as_ref().and_then(|admitted| {
            if !admitted.matches_review(&self.controller.snapshot()) {
                return None;
            }
            let review = self.review.as_ref()?;
            let original = review.projection().ok()?;
            (host_key(&original.context) == admitted.share)
                .then(|| review.failed_opening_cancellation())
                .flatten()
        });
        stop.request_stop();
        let mut closure = stop.stop_and_join().await;
        let result = async {
            if !closure.can_finish_local_cleanup() {
                if self
                    .ledger
                    .as_ref()
                    .is_some_and(|ledger| ledger.upload_pending())
                    && let Ok(projection) = stop.projection()
                {
                    self.publish_upload_pending(&projection);
                }
                return Err(ui::Issue::Unavailable);
            }
            let projection = stop.projection().map_err(unavailable)?;
            let cleanup = match stop.upload_cleanup() {
                Ok(cleanup) => cleanup,
                Err(_) => {
                    self.publish_upload_pending(&projection);
                    return Err(ui::Issue::Unavailable);
                }
            };
            if self
                .ledger
                .as_ref()
                .is_some_and(|ledger| ledger.upload_pending())
            {
                if self
                    .ledger
                    .as_ref()
                    .and_then(|ledger| ledger.state.host_upload.as_ref())
                    .is_none_or(|saved| host_key(&projection.context) != saved.key())
                {
                    return Err(ui::Issue::Changed);
                }
                // Publish real pending cleanup before durable consumption or ACK;
                // every failure below leaves this exact original visibly owned.
                self.publish_upload_cleanup(&projection, &cleanup);
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .consume_upload_results(&cleanup)
                    .map_err(unavailable)?;
                for receipt in &cleanup.receipts {
                    if !receipt.receipt.terminal() {
                        self.publish_upload_cleanup(&projection, &cleanup);
                        return Err(ui::Issue::Unavailable);
                    }
                    stop.acknowledge_upload(receipt.clone())
                        .await
                        .map_err(unavailable)?;
                }
                let actual = stop.upload_cleanup().map_err(unavailable)?;
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .consume_upload_results(&actual)
                    .map_err(unavailable)?;
                if !actual.staging_retired || !actual.receipts.is_empty() {
                    self.publish_upload_cleanup(&projection, &actual);
                    return Err(ui::Issue::Unavailable);
                }
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .finish_upload(&actual)
                    .map_err(unavailable)?;
            } else if cleanup.storage_entered
                && (!cleanup.staging_retired || !cleanup.receipts.is_empty())
            {
                self.publish_upload_cleanup(&projection, &cleanup);
                return Err(ui::Issue::Unavailable);
            }
            // The original receipt consumption and actual staging checks above
            // still precede release. Notification metadata is separate durable debt.
            if let Some(pending) = closure.deferred_notification.clone()
                && !self.deferred_notifications.contains(&pending)
            {
                self.deferred_notifications.push(pending);
            }
            self.refresh_notification_projection().await?;
            self.additions = None;
            if self.controller.stopping.load(Ordering::Acquire) {
                // Final retirement relinquishes only joined capabilities.
                self.review = None;
                self.export = None;
                self.host_stop = None;
                self.review_audience = None;
                self.host_stopped = false;
                self.controller.stops.lock().map_err(unavailable)?.host = None;
                self.controller.publish(|p| {
                    p.own.clear();
                    if matches!(p.screen, ui::Screen::Review(_)) {
                        p.screen = ui::Screen::Overview;
                    }
                });
                return Ok(());
            }
            if let Some(review) = &mut self.review {
                // Some means the original approval committed before Start failed.
                // None means the uncommitted review released/restored its old owner.
                if let Some(stopped) = review.recover_stopped_export().map_err(unavailable)? {
                    self.export = Some(stopped);
                }
            }
            self.review = None;
            self.review_audience = None;
            self.host_stopped = self.export.is_some();
            self.host_stop = self.export.as_ref().map(LinuxFolderExport::stop_handle);
            self.controller.stops.lock().map_err(unavailable)?.host = self.host_stop.clone();
            let row = if let Some(owner) = self.export.as_ref() {
                Some(host_row(&owner.projection().await.map_err(unavailable)?)?)
            } else {
                None
            };
            self.controller.publish(|p| {
                p.own = row.into_iter().collect();
                if matches!(p.screen, ui::Screen::Review(_)) {
                    p.screen = ui::Screen::Overview;
                }
            });
            *self
                .controller
                .cancelled_review
                .lock()
                .map_err(unavailable)? = None;
            Ok(())
        }
        .await;
        // A failed Cancel retains every diagnostic. Only the exact presented
        // opening failure can become history after all original cleanup gates.
        if result.is_ok()
            && let (Some(admitted), Some(acknowledgement)) = (admitted, acknowledgement)
            && let Some(error) = acknowledgement.acknowledge(&mut closure)
        {
            let history = AcknowledgedReviewFailure {
                review: admitted.review,
                share: admitted.share,
                error,
            };
            if !self.acknowledged_review_failures.iter().any(|saved| {
                saved.review == history.review
                    && saved.share == history.share
                    && saved.error == history.error
            }) {
                // Recent acknowledged operation history is bounded; unresolved
                // errors below are never pruned or reclassified by this limit.
                if self.acknowledged_review_failures.len() == MAX_CATALOG {
                    self.acknowledged_review_failures.remove(0);
                }
                self.acknowledged_review_failures.push(history);
            }
        }
        for error in closure.errors {
            if !self.errors.contains(&error) {
                self.errors.push(error);
            }
        }
        result
    }
    fn publish_upload_pending(&self, projection: &LinuxFolderProjection) {
        let saved = self
            .ledger
            .as_ref()
            .and_then(|ledger| ledger.state.host_upload.as_ref());
        let cleanup = LinuxNewFileUploadCleanup {
            // Unknown staging state is explicitly pending, never retired.
            storage_entered: false,
            staging_retired: false,
            recovery_locator: saved.and_then(|saved| saved.recovery_locator.clone()),
            receipts: Vec::new(),
        };
        self.publish_upload_cleanup(projection, &cleanup);
    }
    fn publish_upload_cleanup(
        &self,
        projection: &LinuxFolderProjection,
        cleanup: &LinuxNewFileUploadCleanup,
    ) {
        let mut row = host_row(projection).unwrap_or_else(|_| ui::OwnShare {
            key: host_key(&projection.context),
            name: "Shared folder".into(),
            local_path: projection.selected_path.display().to_string(),
            recipients: ui::AccessSummary::Unavailable(ui::Issue::Changed),
            phase: ui::ExportPhase::Stopped,
            cleanup_pending: true,
            io_joined: projection.io_joined,
            provider_outputs_settled: projection.provider_outputs_settled,
            notification_pending: false,
            announcement_incomplete: false,
            stop_available: false,
            manage_access_available: false,
            additions: None,
            upload_cleanup: None,
        });
        row.additions = None;
        row.cleanup_pending = true;
        row.stop_available = !self.controller.stopping.load(Ordering::Acquire);
        row.manage_access_available = false;
        let mut upload_cleanup = upload_cleanup_summary(cleanup);
        // The durable consumption/retirement step can still be owed even when
        // the latest filesystem observation itself is already settled.
        upload_cleanup.cleanup_pending = true;
        row.upload_cleanup = Some(upload_cleanup);
        self.controller.publish(|p| {
            p.own = vec![row];
            p.choose_available = false;
            p.screen = ui::Screen::Overview;
        });
    }
    async fn browse(&mut self, key: ui::ShareKey) -> Result<()> {
        if self.browser.is_some() || self.worker.is_some() {
            return Err(ui::Issue::Unavailable);
        }
        let index = self
            .available
            .iter()
            .position(|h| h.key() == key)
            .ok_or(ui::Issue::Changed)?;
        let handle = self.available[index].clone();
        handle.validate()?;
        let access = self
            .client
            .resource_access(&key.resource.resource_id, &key.public_key)
            .await
            .map_err(unavailable)?;
        if access.key != handle.access.key
            || access.public_key != handle.access.public_key
            || !access.can_read
        {
            return Err(ui::Issue::PermissionLost);
        }
        // Persist the operation before dispatch. A failed/ambiguous open is never
        // replaced by a new identity; cleanup retires this exact durable prefix.
        let target = if key.account_id == self.context.account_id {
            Target::device(key.device_id.clone())
        } else {
            Target::account_device(key.account_id.clone(), key.device_id.clone())
        };
        let metadata = BTreeMap::from([
            (
                "centeral.live_folder.export_id".into(),
                key.export_id.clone(),
            ),
            (
                "centeral.live_folder.export_revision".into(),
                key.revision.to_string(),
            ),
        ]);
        let operation = self
            .ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .begin()
            .map_err(unavailable)?;
        #[cfg(test)]
        self.controller
            .picker_trace
            .lock()
            .expect("owned picker trace")
            .admitted_sessions
            .push(operation.clone());
        let before = self
            .client
            .poll_events(0, 512)
            .await
            .map_err(unavailable)?
            .last()
            .map_or(0, |e| e.sequence);
        let session = self
            .client
            .open_session_idempotent(
                operation.clone(),
                target,
                wire::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata,
            )
            .await
            .map_err(unavailable)?;
        let opened = self.await_open(&session.id, before).await?;
        let Event::SessionChanged(session) = &opened.event else {
            return Err(ui::Issue::Changed);
        };
        let peer = self
            .client
            .session_peer(&session.id)
            .await
            .map_err(unavailable)?;
        if peer.account_public_key != key.account_id
            || peer.device_id != key.device_id
            || !peer.initiated_by_local
        {
            return Err(ui::Issue::Changed);
        }
        let context = RequestContext {
            registration: self.registration.clone().ok_or(ui::Issue::Unavailable)?,
            session: session.clone(),
            peer,
            export_id: key.export_id.clone(),
            export_revision: key.revision,
        };
        let requester = FolderRequester::adopt(self.context.endpoint.clone(), context, opened)
            .await
            .map_err(unavailable)?;
        self.controller.stops.lock().map_err(unavailable)?.request = Some(requester.stop_handle());
        let name = handle.resource.display_name.clone();
        self.browser = Some(Browser {
            handle,
            requester,
            parents: Vec::new(),
        });
        self.controller.publish(|p| {
            p.screen = ui::Screen::Browse(ui::Listing {
                id: OpaqueId::new(),
                share: key,
                name,
                device_name: "Authenticated device".into(),
                directory_handle: "root".into(),
                parent: None,
                state: ui::CatalogState::Loading,
                entries: Vec::new(),
                next_cursor: None,
                back_available: false,
                refresh_available: false,
                browse_available: false,
                save_copy_available: false,
                copy: None,
            })
        });
        self.list("root".into(), None).await
    }
    async fn await_open(&self, id: &str, mut cursor: u64) -> Result<EventRecord> {
        let end = tokio::time::Instant::now() + REQUEST_WAIT;
        while tokio::time::Instant::now() < end {
            self.check_context().await?;
            for event in self
                .client
                .wait_events(cursor, 128, Duration::from_secs(1))
                .await
                .map_err(unavailable)?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(session) = &event.event
                    && session.id == id
                {
                    if session.status == SessionStatus::Open {
                        return Ok(event);
                    }
                    if matches!(
                        session.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    ) {
                        return Err(ui::Issue::Unavailable);
                    }
                }
            }
        }
        Err(ui::Issue::Unavailable)
    }
    async fn list(&mut self, directory: String, cursor: Option<String>) -> Result<()> {
        let current = match self.controller.snapshot().screen {
            ui::Screen::Browse(r) => r,
            _ => return Err(ui::Issue::Changed),
        };
        let browser = self.browser.as_mut().ok_or(ui::Issue::Unavailable)?;
        if browser.handle.key() != current.share {
            return Err(ui::Issue::Changed);
        }
        if !navigation_within_bound(&browser.parents, &current.directory_handle, &directory) {
            return Err(ui::Issue::Unavailable);
        }
        let (request, outputs) = browser
            .requester
            .request(
                RequestOperation::Browse {
                    operation: wire::FolderReadOperation::List {
                        directory: directory.clone(),
                        cursor,
                    },
                },
                REQUEST_WAIT,
            )
            .await
            .map_err(unavailable)?;
        let [
            wire::FolderReadResult::Entries {
                entries,
                next_cursor,
            },
        ] = outputs.as_slice()
        else {
            return Err(output_issue(&outputs));
        };
        if directory != current.directory_handle {
            if browser.parents.last().is_some_and(|p| p.1 == directory) {
                browser.parents.pop();
            } else {
                browser
                    .parents
                    .push((current.name, current.directory_handle));
            }
        }
        let parent = browser.parents.last().cloned();
        self.controller.publish(|p| {
            if let ui::Screen::Browse(r) = &mut p.screen {
                r.directory_handle = directory;
                r.parent = parent;
                r.entries = entries.clone();
                r.next_cursor = next_cursor.clone();
                r.state = ui::CatalogState::Ready;
            }
        });
        browser.requester.acknowledge(request).map_err(unavailable)
    }
    async fn save_copy(&mut self, item: wire::FolderEntry) -> Result<()> {
        if self.worker.is_some()
            || self.outcome.is_some()
            || self.destination_cleaned
            || self.destination_cleanup_failed
            || self
                .ledger
                .as_ref()
                .is_some_and(|l| l.state.destination.is_some())
        {
            return Err(ui::Issue::Unavailable);
        }
        self.picker_failure = None;
        let destination = match self.controller.select_path(false, &item.name).await {
            Ok(destination) => destination,
            Err(issue) => {
                self.picker_failure = Some(issue);
                return Err(issue);
            }
        };
        self.check_context().await?;
        if self.cancelled() {
            return self.cancelled_copy().await;
        }
        let Some(destination) = destination else {
            return self.cancelled_copy().await;
        };
        let path = destination;
        self.copy_path = Some(path.clone());
        let parent = path.parent().ok_or(ui::Issue::Io)?.to_path_buf();
        let selected_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(ui::Issue::Io)?
            .to_owned();
        let browser = self.browser.as_mut().ok_or(ui::Issue::Unavailable)?;
        #[cfg(test)]
        self.controller.picker_effect(2);
        let (open_request, identity) = copy::open_copy(
            &mut browser.requester,
            item.handle,
            fresh_id(),
            REQUEST_WAIT,
        )
        .await
        .map_err(unavailable)?;
        self.ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .retain_destination(DestinationIntent {
                identity: identity.clone(),
                destination: path.clone(),
            })
            .map_err(unavailable)?;
        let selected_identity = identity.clone();
        #[cfg(test)]
        self.controller.picker_effect(3);
        let storage_result = tokio::task::spawn_blocking(move || {
            let proof = RootProof::open_existing(&parent)
                .map_err(|_| "Destination unavailable".to_owned())?;
            let dir = Dir::open_ambient_dir(&parent, cap_std::ambient_authority())
                .map_err(|_| "Destination unavailable".to_owned())?;
            copy::CopyDestination::create(dir, proof, selected_identity, selected_name)
        })
        .await;
        let storage = match storage_result {
            Ok(Ok(storage)) => storage,
            Ok(Err(_)) => {
                self.destination_cleanup_failed = true;
                return Err(ui::Issue::Io);
            }
            Err(_) => {
                self.destination_cleanup_failed = true;
                self.ownership_uncertain = true;
                return Err(ui::Issue::Io);
            }
        };
        let worker = copy::CopyWorker::start(storage);
        let stop = worker.stop_handle();
        self.worker = Some(worker);
        let cancellation = copy::CopyCancellation::for_original(
            &self
                .browser
                .as_ref()
                .ok_or(ui::Issue::Unavailable)?
                .requester,
            self.worker.as_ref().ok_or(ui::Issue::Unavailable)?,
        )
        .map_err(unavailable)?;
        {
            let mut stops = self.controller.stops.lock().map_err(unavailable)?;
            stops.copy = Some(stop);
            stops.cancellation = Some(cancellation);
        }
        self.browser
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .requester
            .acknowledge(open_request)
            .map_err(unavailable)?;
        let transfer = self.receive(&identity).await;
        if transfer.is_err() {
            self.controller.cancel_copy();
        }
        let outcome = loop {
            if let Some(outcome) = self
                .worker
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .join(JOIN_POLL)
                .await
                .map_err(unavailable)?
            {
                break outcome;
            }
        };
        self.worker = None;
        self.controller.stops.lock().map_err(unavailable)?.copy = None;
        let receipt = outcome.result.as_ref().ok().cloned();
        self.outcome = Some(outcome);
        if let Some(receipt) = receipt {
            #[cfg(test)]
            self.controller
                .joined_receipts
                .lock()
                .expect("owned receipt lock")
                .push(receipt.clone());
            // The only Committed constructor is fed by a joined storage receipt.
            self.controller.publish(|p| {
                if let ui::Screen::Browse(r) = &mut p.screen
                    && let Some(c) = &mut r.copy
                {
                    c.phase = committed(&receipt, &path);
                    c.cancel_available = false;
                }
            });
            if let Ok(finish) = transfer
                && copy::close_completed_copy(
                    &mut self
                        .browser
                        .as_mut()
                        .ok_or(ui::Issue::Unavailable)?
                        .requester,
                    &identity,
                    finish,
                    &receipt,
                    REQUEST_WAIT,
                )
                .await
                .is_err()
            {
                self.errors.push(
                    "Destination committed; remote cleanup acknowledgment not observed".into(),
                );
            }
        } else {
            self.controller.publish(|p| {
                if let ui::Screen::Browse(r) = &mut p.screen
                    && let Some(c) = &mut r.copy
                {
                    c.phase = ui::CopyPhase::Failed(if self.cancelled() {
                        ui::Issue::Cancelled
                    } else {
                        ui::Issue::Io
                    });
                    c.cancel_available = false;
                }
            });
        }
        self.clean_destination().await?;
        self.settle_session().await?;
        self.browser = None;
        self.join_close_jobs().await?;
        self.controller.publish(|p| {
            if let ui::Screen::Browse(r) = &mut p.screen
                && let Some(c) = &mut r.copy
            {
                c.cleanup_pending = false;
            }
        });
        Ok(())
    }
    async fn receive(&mut self, identity: &copy::CopyIdentity) -> Result<u64> {
        let controller = self.controller.clone();
        let requester = &mut self
            .browser
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .requester;
        let worker = self.worker.as_mut().ok_or(ui::Issue::Unavailable)?;
        copy::receive_copy(requester, worker, identity, REQUEST_WAIT, move |progress| {
            controller.publish(|p| {
                if let ui::Screen::Browse(r) = &mut p.screen
                    && let Some(c) = &mut r.copy
                {
                    c.phase = match progress {
                        copy::CopyProgress::Receiving { bytes, total } => {
                            ui::CopyPhase::Receiving {
                                bytes,
                                total: Some(total),
                            }
                        }
                        copy::CopyProgress::Verifying => ui::CopyPhase::Verifying,
                    };
                }
            });
        })
        .await
        .map_err(unavailable)
    }
    fn cancelled(&self) -> bool {
        self.controller.stopping.load(Ordering::Acquire)
            || self
                .controller
                .stops
                .lock()
                .map_or(true, |s| s.copy_cancelled)
    }
    async fn cancelled_copy(&mut self) -> Result<()> {
        self.controller.cancel_copy();
        self.drain_copy().await
    }
    async fn clean_destination(&mut self) -> Result<()> {
        if self.ownership_uncertain || self.destination_cleanup_failed {
            return Err(ui::Issue::Io);
        }
        if self.destination_cleaned {
            return Ok(());
        }
        if self.outcome.is_none() {
            if self
                .ledger
                .as_ref()
                .is_some_and(|ledger| ledger.state.destination.is_some())
            {
                self.destination_cleanup_failed = true;
                return Err(ui::Issue::Io);
            }
            return Ok(());
        }
        let mut outcome = self.outcome.take().ok_or(ui::Issue::Io)?;
        let task = tokio::task::spawn_blocking(move || {
            let result = outcome.destination.cleanup_owned_partial();
            (outcome, result)
        });
        match task.await {
            Ok((outcome, result)) => {
                self.outcome = Some(outcome);
                self.destination_cleanup_failed = result.is_err();
                result.map_err(|_| ui::Issue::Io)?;
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Io)?
                    .destination_resolved()
                    .map_err(unavailable)?;
                self.destination_cleaned = true;
                Ok(())
            }
            Err(_) => {
                self.ownership_uncertain = true;
                Err(ui::Issue::Io)
            }
        }
    }
    async fn join_close_jobs(&mut self) -> Result<()> {
        let jobs = match self.controller.close_jobs.lock() {
            Ok(mut jobs) => std::mem::take(&mut *jobs),
            Err(_) => return Err(ui::Issue::Io),
        };
        self.join_registered_close_jobs(jobs).await
    }
    async fn join_registered_close_jobs(&mut self, jobs: Vec<CloseJob>) -> Result<()> {
        let mut join_failed = false;
        for job in jobs {
            match job.await {
                Ok(Ok(())) => {},
                Ok(Err(_)) => self.errors.push("Original local Close acknowledgment failed; operation retirement checked separately".into()),
                Err(_) => { self.ownership_uncertain = true; join_failed = true; }
            }
        }
        if join_failed {
            Err(ui::Issue::Io)
        } else {
            Ok(())
        }
    }
    async fn drain_copy(&mut self) -> Result<()> {
        if let Some(worker) = &mut self.worker {
            worker.stop();
            match worker.join(JOIN_POLL).await {
                Ok(Some(outcome)) => {
                    self.outcome = Some(outcome);
                    self.worker = None;
                }
                Ok(None) => return Err(ui::Issue::Unavailable),
                Err(_) => {
                    self.ownership_uncertain = true;
                    return Err(ui::Issue::Io);
                }
            }
        }
        // Cancellation after the commit gate won cannot relabel a joined commit.
        let committed = self
            .outcome
            .as_ref()
            .and_then(|o| o.result.as_ref().ok())
            .zip(self.copy_path.as_ref())
            .map(|(receipt, path)| committed(receipt, path));
        let terminal_issue = self.picker_failure.unwrap_or(ui::Issue::Cancelled);
        self.controller.publish(|p| {
            if let ui::Screen::Browse(r) = &mut p.screen
                && let Some(c) = &mut r.copy
            {
                c.phase = committed.unwrap_or(ui::CopyPhase::Failed(terminal_issue));
                c.cancel_available = false;
            }
        });
        let destination = self.clean_destination().await;
        let session = self.settle_session().await;
        let closes = self.join_close_jobs().await;
        if session.is_ok() {
            self.browser = None;
        }
        destination?;
        session?;
        closes?;
        {
            let mut stops = self.controller.stops.lock().map_err(unavailable)?;
            stops.copy = None;
            stops.cancellation = None;
            stops.copy_cancelled = false;
        }
        self.controller.publish(|p| {
            if let ui::Screen::Browse(r) = &mut p.screen
                && let Some(c) = &mut r.copy
            {
                c.cleanup_pending = false;
            }
        });
        Ok(())
    }
    async fn settle_session(&mut self) -> Result<()> {
        let Some(ledger) = self.ledger.as_mut() else {
            return Ok(());
        };
        let Some(operation) = ledger.pending() else {
            return Ok(());
        };
        if let Some(session) = self
            .client
            .session_operation(operation.clone())
            .await
            .map_err(unavailable)?
            && !matches!(
                session.status,
                SessionStatus::Closed | SessionStatus::Rejected
            )
        {
            self.client
                .close_session(&session.id)
                .await
                .map_err(unavailable)?;
            let observed = self
                .client
                .session_operation(operation.clone())
                .await
                .map_err(unavailable)?
                .ok_or(ui::Issue::Unavailable)?;
            if !matches!(
                observed.status,
                SessionStatus::Closed | SessionStatus::Rejected
            ) {
                return Err(ui::Issue::Unavailable);
            }
        }
        // Retiring also fences an uncertain, not-yet-observed Open. No replacement
        // namespace/operation may be used while this exact retirement is unknown.
        self.client
            .retire_session_operations_through(&operation.namespace, operation.sequence)
            .await
            .map_err(unavailable)?;
        ledger.retired().map_err(unavailable)?;
        #[cfg(test)]
        self.controller
            .picker_trace
            .lock()
            .expect("owned picker trace")
            .retired_sessions
            .push(operation);
        {
            let mut stops = self.controller.stops.lock().map_err(unavailable)?;
            stops.request = None;
            if self.worker.is_none() {
                stops.cancellation = None;
                stops.copy = None;
            }
        }
        Ok(())
    }
    async fn refresh_notification_projection(&self) -> Result<()> {
        let pending = self
            .runtime
            .pending_linux_folder_notifications(APP)
            .await
            .map_err(unavailable)?;
        let count = pending
            .iter()
            .filter(|pending| pending.account() == self.context.account_id)
            .count();
        self.controller
            .publish(|view| view.pending_notifications = count);
        Ok(())
    }
    async fn cleanup(&mut self) -> bool {
        self.controller.cancel_copy();
        let outbound = self.cleanup_outbound().await;
        let copy = self.drain_copy().await;
        let inspection = self.close_inspection(None).await;
        let host = self.close_host().await;
        let failure = outbound
            .err()
            .map(|issue| (CleanupStage::Outbound, issue))
            .or_else(|| copy.err().map(|issue| (CleanupStage::Copy, issue)))
            .or_else(|| {
                inspection
                    .err()
                    .map(|issue| (CleanupStage::Inspection, issue))
            })
            .or_else(|| host.err().map(|issue| (CleanupStage::Host, issue)))
            .or_else(|| {
                self.ownership_uncertain
                    .then_some((CleanupStage::Ownership, ui::Issue::Unavailable))
            });
        if let Some((stage, issue)) = failure {
            self.controller.set_cleanup_failure(stage, issue);
            return false;
        }
        self.controller.clear_cleanup_failure();
        self.browser = None;
        true
    }
}
fn navigation_within_bound(parents: &[(String, String)], current: &str, destination: &str) -> bool {
    destination == current
        || parents.last().is_some_and(|p| p.1 == destination)
        || parents.len() < MAX_BREADCRUMBS
}
impl Actor {
    async fn refresh_host_projection(&self) -> Result<()> {
        // Reapproval can retain the previous stopped Export while cleanup
        // belongs to the new Review. Prefer that exact debt before old rows.
        if let Some(saved) = self
            .ledger
            .as_ref()
            .and_then(|ledger| ledger.state.host_upload.as_ref())
            .filter(|saved| !saved.retired)
            && let Some(mut pending) = self
                .controller
                .snapshot()
                .own
                .into_iter()
                .find(|row| row.key == saved.key() && row.upload_cleanup.is_some())
        {
            self.check_context().await?;
            if let Some(stop) = &self.host_stop {
                let projection = stop.projection().map_err(unavailable)?;
                if host_key(&projection.context) != pending.key {
                    return Err(ui::Issue::Changed);
                }
                if let Ok(fresh) = host_row(&projection) {
                    pending = fresh;
                }
            }
            self.retain_upload_cleanup(&mut pending);
            self.controller.publish(|p| p.own = vec![pending]);
            return Ok(());
        }
        let Some(export) = &self.export else {
            return Ok(());
        };
        let row = export
            .projection()
            .await
            .map_err(unavailable)
            .and_then(|projection| host_row(&projection));
        self.check_context().await?;
        match row {
            Ok(mut row) => {
                if self.fill_additions_row(&mut row).await.is_err() {
                    row.additions = None;
                }
                self.retain_upload_cleanup(&mut row);
                self.controller.publish(|p| p.own = vec![row]);
            }
            Err(issue) => {
                self.controller.publish(|p| {
                    for row in &mut p.own {
                        row.recipients = ui::AccessSummary::Unavailable(issue);
                        row.additions = None;
                        row.manage_access_available = false;
                    }
                });
                return Err(issue);
            }
        }
        Ok(())
    }

    fn retain_upload_cleanup(&self, row: &mut ui::OwnShare) {
        let Some(saved) = self
            .ledger
            .as_ref()
            .and_then(|ledger| ledger.state.host_upload.as_ref())
            .filter(|saved| !saved.retired && saved.key() == row.key)
        else {
            return;
        };
        let previous = self
            .controller
            .snapshot()
            .own
            .into_iter()
            .find(|old| old.key == row.key)
            .and_then(|old| old.upload_cleanup);
        if !matches!(
            row.phase,
            ui::ExportPhase::Stopped | ui::ExportPhase::Stopping | ui::ExportPhase::Failed(_)
        ) && previous.is_none()
        {
            return;
        }
        let observed = self
            .host_stop
            .as_ref()
            .and_then(|stop| stop.upload_cleanup().ok())
            .map(|cleanup| upload_cleanup_summary(&cleanup));
        let mut cleanup = observed.or(previous).unwrap_or(ui::UploadCleanup {
            storage_entered: false,
            staging_retired: false,
            recovery_locator: saved.recovery_locator.clone(),
            retained_receipts: saved.consumed.len(),
            cleanup_pending: true,
            retained_recovery: self.cold_upload_recovery,
        });
        cleanup.cleanup_pending = true;
        row.upload_cleanup = Some(cleanup);
        row.additions = None;
        row.cleanup_pending = true;
        row.manage_access_available = false;
        row.stop_available =
            self.host_stop.is_some() && !self.controller.stopping.load(Ordering::Acquire);
    }

    async fn original_policy_target(&self, key: &ui::ShareKey) -> Result<FolderPolicyTarget> {
        if self.host_stopped || self.review.is_some() {
            return Err(ui::Issue::Changed);
        }
        let export = self.export.as_ref().ok_or(ui::Issue::Changed)?;
        let registration = self.registration.as_ref().ok_or(ui::Issue::Changed)?;
        let projection = export.projection().await.map_err(unavailable)?;
        if self.controller.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Cancelled);
        }
        if export.provider_instance() != registration.provider_instance
            || host_key(&projection.context) != *key
            || projection.context.account != self.context.account_id
            || projection.phase != LinuxFolderPhase::Sharing
        {
            return Err(ui::Issue::Changed);
        }
        Ok(FolderPolicyTarget {
            provider_instance: registration.provider_instance.clone(),
            export_id: projection.context.export_id,
            export_revision: projection.context.revision,
        })
    }

    async fn open_access(&mut self, key: ui::ShareKey, editor: OpaqueId) -> Result<()> {
        let target = self.original_policy_target(&key).await?;
        let policy = self
            .client
            .folder_policy(target.clone())
            .await
            .map_err(policy_issue)?;
        self.check_context().await?;
        if self.original_policy_target(&key).await? != target {
            return Err(ui::Issue::Changed);
        }
        let recipients = policy_summary(&policy, &key, false, vec![])?;
        let access = access_choices(&policy)?;
        let row = self
            .controller
            .snapshot()
            .own
            .into_iter()
            .find(|row| row.key == key)
            .ok_or(ui::Issue::Changed)?;
        let id = OpaqueId::new();
        self.access_review = Some(AccessOwner {
            editor,
            review: id,
            key: key.clone(),
            current: policy,
            preview: None,
        });
        self.controller.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id,
                key,
                name: row.name,
                local_path: row.local_path,
                recipients,
                purpose: ui::ReviewPurpose::ManageAccess {
                    editor,
                    preview: None,
                    recovery: false,
                    apply_available: false,
                },
                access: Some(access),
                additions: None,
                phase: ui::ExportPhase::Ready,
                start_available: false,
                cancel_available: true,
            })
        });
        Ok(())
    }

    async fn preview_access(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
        policy: FolderPolicy,
    ) -> Result<()> {
        let ui::Screen::Review(shown) = self.controller.snapshot().screen else {
            return Err(ui::Issue::Changed);
        };
        let choices = shown.access.as_ref().ok_or(ui::Issue::Changed)?;
        if shown.id != id || shown.key != key || !draft_admissible(choices, &policy) {
            return Err(ui::Issue::Changed);
        }
        if matches!(shown.purpose, ui::ReviewPurpose::StartSharing) {
            let retained = self.review.as_mut().ok_or(ui::Issue::Changed)?;
            retained.preview_policy(policy).await.map_err(unavailable)?;
            let observed = retained.ready().await.map_err(unavailable)?;
            self.check_context().await?;
            if host_key(&observed.context) != key {
                return Err(ui::Issue::Changed);
            }
            let recipients = audience_summary(&observed)?;
            if !matches!(recipients, ui::AccessSummary::Current(_)) {
                return Err(ui::Issue::Changed);
            }
            let access = access_choices(
                observed
                    .audience
                    .policy
                    .as_ref()
                    .ok_or(ui::Issue::Changed)?,
            )?;
            let prepared = self.additions.is_some()
                || self
                    .ledger
                    .as_ref()
                    .is_some_and(|ledger| ledger.upload_pending());
            let start_available = !prepared && initial_start_available(&observed);
            let additions = Some(if prepared {
                ui::AdditionsPreparation::Unavailable(ui::Issue::Changed)
            } else {
                ui::AdditionsPreparation::Available {
                    policy_revision: observed
                        .audience
                        .policy
                        .as_ref()
                        .ok_or(ui::Issue::Changed)?
                        .revision,
                    prepare_available: start_available,
                }
            });
            self.review_audience = Some(observed.audience.clone());
            self.controller.publish(|p| {
                p.screen = ui::Screen::Review(ui::Review {
                    id: OpaqueId::new(),
                    key,
                    name: shown.name,
                    local_path: shown.local_path,
                    recipients,
                    purpose: ui::ReviewPurpose::StartSharing,
                    access: Some(access),
                    additions,
                    phase: ui::ExportPhase::Ready,
                    start_available,
                    cancel_available: true,
                })
            });
            return Ok(());
        }
        let original = self.access_review.as_mut().ok_or(ui::Issue::Changed)?;
        if original.review != id || original.key != key {
            return Err(ui::Issue::Changed);
        }
        original.preview = None;
        let base = original.current.clone();
        let target = self.original_policy_target(&key).await?;
        if base.scope.target != target {
            return Err(ui::Issue::Changed);
        }
        let preview = self
            .client
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: target.clone(),
                policy,
            })
            .await
            .map_err(policy_issue)?;
        self.check_context().await?;
        if self.original_policy_target(&key).await? != target
            || preview.update.scope != base.scope
            || preview.update.expected_revision != base.revision
        {
            return Err(ui::Issue::Changed);
        }
        let proposed = preview_state(&preview)?;
        let recipients = policy_summary(&proposed, &key, true, vec![])?;
        let access = access_choices(&proposed)?;
        let new_id = OpaqueId::new();
        let preview_id = OpaqueId::new();
        let original = self.access_review.as_mut().ok_or(ui::Issue::Changed)?;
        original.review = new_id;
        original.preview = Some((preview_id, preview));
        let editor = original.editor;
        self.controller.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id: new_id,
                key,
                name: shown.name,
                local_path: shown.local_path,
                recipients,
                purpose: ui::ReviewPurpose::ManageAccess {
                    editor,
                    preview: Some(preview_id),
                    recovery: false,
                    apply_available: true,
                },
                access: Some(access),
                additions: None,
                phase: ui::ExportPhase::Ready,
                start_available: false,
                cancel_available: true,
            })
        });
        Ok(())
    }

    async fn apply_access(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
        preview_id: OpaqueId,
    ) -> Result<()> {
        let original = self.access_review.as_mut().ok_or(ui::Issue::Changed)?;
        if original.review != id || original.key != key {
            return Err(ui::Issue::Changed);
        }
        // Consume before any await. An uncertain outcome can only be recovered
        // with Get and a fresh explicit preview, never by replaying this update.
        let (actual_id, preview) = original.preview.take().ok_or(ui::Issue::Changed)?;
        if actual_id != preview_id {
            return Err(ui::Issue::Changed);
        }
        let target = self.original_policy_target(&key).await?;
        if preview.update.scope.target != target {
            return Err(ui::Issue::Changed);
        }
        let updated = self
            .client
            .update_folder_policy(preview.update)
            .await
            .map_err(policy_issue)?;
        self.check_context().await?;
        if self.original_policy_target(&key).await? != target {
            return Err(ui::Issue::Changed);
        }
        let recipients = policy_summary(&updated, &key, false, vec![])?;
        self.access_review = None;
        self.controller.publish(|p| {
            for row in &mut p.own {
                if row.key == key {
                    row.recipients = recipients.clone();
                    row.additions = None;
                }
            }
            p.screen = ui::Screen::Overview;
        });
        // A policy revision may retire additions admission. Only the original
        // export's fresh typed projection can restore that claim.
        self.refresh_host_projection().await
    }

    async fn reload_access(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        let original = self.access_review.as_mut().ok_or(ui::Issue::Changed)?;
        if original.review != id || original.key != key {
            return Err(ui::Issue::Changed);
        }
        original.preview = None;
        let editor = original.editor;
        self.open_access(key, editor).await
    }

    fn cancel_access(&mut self, editor: OpaqueId, key: ui::ShareKey) -> Result<()> {
        settle_admitted_access_cancel(&self.controller, &mut self.access_review, editor, &key);
        Ok(())
    }
}

fn settle_admitted_access_cancel(
    controller: &Controller,
    owner: &mut Option<AccessOwner>,
    editor: OpaqueId,
    key: &ui::ShareKey,
) {
    // Dispatch already checked this editor, visible review and original scope.
    // Preview/Get may rotate its view ID while this admitted Cancel is queued.
    // A completed Apply or replacement editor makes it a harmless stale close;
    // cancellation never replays/undoes policy changes or reports on a new screen.
    controller.settle_access_cancellation(editor, key);
    if !owner
        .as_ref()
        .is_some_and(|original| original.editor == editor && original.key == *key)
    {
        return;
    }
    let failed = matches!(controller.snapshot().screen, ui::Screen::Review(ref review)
        if matches!(review.purpose, ui::ReviewPurpose::ManageAccess { editor: current, recovery: true, .. } if current == editor));
    *owner = None;
    controller.publish(|p| {
        if !matches!(&p.screen, ui::Screen::Review(review) if review.key == *key
            && matches!(review.purpose, ui::ReviewPurpose::ManageAccess { editor: current, .. } if current == editor)) {
            return;
        }
            if failed {
                for row in &mut p.own {
                    if row.key == *key {
                        row.recipients = ui::AccessSummary::Unavailable(ui::Issue::Changed);
                        row.manage_access_available = false;
                    }
                }
            }
            p.screen = ui::Screen::Overview;
    });
}

fn requested_write(policy: &FolderPolicy) -> bool {
    policy.ceiling.write || policy.grants.iter().any(|grant| grant.rights.write)
}
fn initial_start_available(projection: &LinuxFolderProjection) -> bool {
    projection.phase == LinuxFolderPhase::Ready
        && projection.audience.policy_current
        && projection.audience.policy_prospective
        && projection.audience.policy.as_ref().is_some_and(|policy| {
            matches!(
                policy.mode,
                centeral_sdk::live_folder_policy::FolderPolicyMode::LegacyReadOnly
                    | centeral_sdk::live_folder_policy::FolderPolicyMode::Explicit
            )
        })
}
fn draft_admissible(choices: &ui::AccessChoices, policy: &FolderPolicy) -> bool {
    policy.validate().is_ok()
        && (!policy.ceiling.write || choices.policy.ceiling.write)
        && policy.grants.iter().all(|grant| {
            (!grant.rights.write
                || choices
                    .policy
                    .grants
                    .iter()
                    .any(|old| old.principal == grant.principal && old.rights.write))
                && (choices
                    .options
                    .iter()
                    .any(|option| option.principal == grant.principal && option.add_available)
                    || choices.policy.grants.contains(grant))
        })
}
fn additions_draft_admissible(choices: &ui::AccessChoices, policy: &FolderPolicy) -> bool {
    policy.validate().is_ok()
        && policy.ceiling.write
        && policy.ceiling.read
        && policy.grants.iter().all(|grant| {
            choices
                .options
                .iter()
                .any(|option| option.principal == grant.principal && option.add_available)
                || choices.policy.grants.contains(grant)
        })
}
fn additions_summary(
    audience: &LinuxNewFileUploadAudience,
    key: &ui::ShareKey,
    reviewed: &LinuxNewFileUploadReview,
    armed: bool,
) -> Result<ui::AdditionsAudience> {
    let linked_devices = audience
        .linked_devices
        .iter()
        .map(|device| ui::AccessDevice {
            id: device.id.clone(),
            name: one_line(&device.name),
        })
        .collect::<Vec<_>>();
    let _ = policy_summary(
        &audience.policy,
        key,
        audience.prospective,
        linked_devices.clone(),
    )?;
    if !reviewed.new_file_only
        || reviewed.max_file_bytes == 0
        || reviewed.max_receiving_bytes == 0
        || audience.prospective == armed
        || audience.accounts.len() != audience.policy.accounts.len()
    {
        return Err(ui::Issue::Changed);
    }
    let mut unique = std::collections::BTreeSet::new();
    let accounts = audience
        .accounts
        .iter()
        .map(|account| {
            if !unique.insert(&account.account)
                || !audience
                    .policy
                    .accounts
                    .iter()
                    .any(|metadata| metadata.account == account.account)
            {
                return Err(ui::Issue::Changed);
            }
            Ok(ui::AdditionsAccount {
                account: account.account.clone(),
                can_add_new_files: account.can_add_new_files,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ui::AdditionsAudience {
        policy: audience.policy.clone(),
        linked_devices,
        prospective: audience.prospective,
        current: true,
        armed,
        new_file_only: reviewed.new_file_only,
        accounts,
        limits: ui::AdditionsLimits {
            max_file_bytes: reviewed.max_file_bytes,
            max_receiving_bytes: reviewed.max_receiving_bytes,
        },
    })
}
fn upload_cleanup_summary(cleanup: &LinuxNewFileUploadCleanup) -> ui::UploadCleanup {
    ui::UploadCleanup {
        storage_entered: cleanup.storage_entered,
        staging_retired: cleanup.staging_retired,
        recovery_locator: cleanup.recovery_locator.clone(),
        retained_receipts: cleanup.receipts.len(),
        cleanup_pending: !cleanup.staging_retired || !cleanup.receipts.is_empty(),
        retained_recovery: false,
    }
}
fn access_choices(state: &FolderPolicyState) -> Result<ui::AccessChoices> {
    state.validate().map_err(|_| ui::Issue::Changed)?;
    let read = FolderRights {
        read: true,
        write: false,
    };
    let policy = state.policy.clone().unwrap_or_else(|| {
        if matches!(
            state.mode,
            centeral_sdk::live_folder_policy::FolderPolicyMode::LegacyReadOnly
        ) {
            FolderPolicy {
                version: 1,
                ceiling: read,
                grants: std::iter::once(FolderGrant {
                    principal: FolderPrincipal::Account {
                        account: state.scope.account.clone(),
                    },
                    rights: read,
                })
                .chain(state.groups.iter().map(|group| FolderGrant {
                    principal: FolderPrincipal::Group {
                        group_id: group.id.clone(),
                    },
                    rights: read,
                }))
                .collect(),
            }
        } else {
            // An unrecognized root has no reusable policy. Its explicit draft starts
            // closed; old-root grants are never promoted into this new approval.
            FolderPolicy {
                version: 1,
                ceiling: FolderRights {
                    read: false,
                    write: false,
                },
                grants: vec![],
            }
        }
    });
    let mut options = state
        .accounts
        .iter()
        .map(|account| ui::AccessOption {
            principal: FolderPrincipal::Account {
                account: account.account.clone(),
            },
            display_name: account.display_name.as_deref().map(one_line),
            is_local: account.is_local,
            add_available: true,
        })
        .chain(state.groups.iter().map(|group| ui::AccessOption {
            principal: FolderPrincipal::Group {
                group_id: group.id.clone(),
            },
            display_name: Some(one_line(&group.name)),
            is_local: false,
            add_available: true,
        }))
        .collect::<Vec<_>>();
    for grant in &policy.grants {
        if !options
            .iter()
            .any(|option| option.principal == grant.principal)
        {
            options.push(ui::AccessOption {
                principal: grant.principal.clone(),
                display_name: None,
                is_local: false,
                add_available: false,
            });
        }
    }
    options.sort_by(|a, b| a.principal.cmp(&b.principal));
    Ok(ui::AccessChoices {
        requested_write_retained: requested_write(&policy),
        policy,
        options,
        preview_available: true,
    })
}
fn preview_state(preview: &FolderPolicyPreview) -> Result<FolderPolicyState> {
    preview.validate().map_err(|_| ui::Issue::Changed)?;
    // A display projection only. Apply retains and consumes the actual update
    // returned by the original Client; this reconstructed view is no authority.
    Ok(FolderPolicyState {
        scope: preview.update.scope.clone(),
        revision: preview
            .update
            .expected_revision
            .checked_add(1)
            .ok_or(ui::Issue::Changed)?,
        mode: centeral_sdk::live_folder_policy::FolderPolicyMode::Explicit,
        policy: Some(preview.update.policy.clone()),
        write_supported: preview.write_supported,
        accounts: preview.accounts.clone(),
        groups: preview.groups.clone(),
        audience: preview.audience.clone(),
    })
}
fn policy_issue(error: centeral_sdk::Error) -> ui::Issue {
    match error {
        centeral_sdk::Error::Rejected { code, .. }
            if code == "folder_policy_review_changed" || code == "folder_policy_epoch_retired" =>
        {
            ui::Issue::Changed
        }
        centeral_sdk::Error::Rejected { code, .. }
            if code == "folder_policy_persistence_failed" =>
        {
            ui::Issue::Io
        }
        _ => ui::Issue::Unavailable,
    }
}

fn unavailable<T>(_: T) -> ui::Issue {
    ui::Issue::Unavailable
}
fn output_issue(outputs: &[wire::FolderReadResult]) -> ui::Issue {
    match outputs {
        [wire::FolderReadResult::Failed { code }] => (*code).into(),
        _ => ui::Issue::Changed,
    }
}
fn host_review_available(review: bool, export: bool, stop: bool, stopped: bool) -> bool {
    !review && ((!export && !stop) || (export && stop && stopped))
}
fn audience_summary(projection: &LinuxFolderProjection) -> Result<ui::AccessSummary> {
    let audience = &projection.audience;
    let context = &projection.context;
    if audience.account != context.account
        || audience.resource != context.resource
        || audience.public_key != context.public_key
    {
        return Err(ui::Issue::Changed);
    }
    if !audience.policy_current {
        return Ok(if projection.phase == LinuxFolderPhase::Opening {
            ui::AccessSummary::Checking
        } else {
            ui::AccessSummary::Unavailable(ui::Issue::Changed)
        });
    }
    let policy = audience.policy.as_ref().ok_or(ui::Issue::Changed)?;
    if policy.accounts != audience.accounts || policy.groups != audience.groups {
        return Err(ui::Issue::Changed);
    }
    policy_summary(
        policy,
        &host_key(context),
        audience.policy_prospective,
        audience
            .linked_devices
            .iter()
            .map(|device| ui::AccessDevice {
                id: device.id.clone(),
                name: one_line(&device.name),
            })
            .collect(),
    )
}
fn policy_summary(
    policy: &FolderPolicyState,
    key: &ui::ShareKey,
    prospective: bool,
    linked_devices: Vec<ui::AccessDevice>,
) -> Result<ui::AccessSummary> {
    policy.validate().map_err(|_| ui::Issue::Changed)?;
    let scope = &policy.scope;
    if scope.target.export_id != key.export_id
        || scope.target.export_revision != key.revision
        || scope.account != key.account_id
        || scope.device != key.device_id
        || scope.resource != key.resource
        || scope.public_key != key.public_key
        || key.app_id != key.resource.app_id
        || policy
            .groups
            .iter()
            .any(|group| !group.resources.contains(&key.resource))
    {
        return Err(ui::Issue::Changed);
    }
    let mut metadata = BTreeMap::new();
    for account in &policy.accounts {
        if account.is_local != (account.account == key.account_id)
            || metadata.insert(&account.account, account).is_some()
        {
            return Err(ui::Issue::Changed);
        }
    }
    if metadata.len() != policy.audience.len() {
        return Err(ui::Issue::Changed);
    }
    let accounts = policy
        .audience
        .iter()
        .map(|rights| {
            let account = metadata.get(&rights.account).ok_or(ui::Issue::Changed)?;
            Ok(ui::AccessAccount {
                rights: rights.clone(),
                display_name: account.display_name.as_deref().map(one_line),
                is_local: account.is_local,
                status: account.status,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ui::AccessSummary::Current(ui::AccessSnapshot {
        prospective,
        policy_revision: policy.revision,
        accounts,
        linked_devices,
        groups: policy.groups.clone(),
    }))
}
fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}
fn host_row(projection: &LinuxFolderProjection) -> Result<ui::OwnShare> {
    let phase = match projection.phase {
        LinuxFolderPhase::Opening => ui::ExportPhase::Opening,
        LinuxFolderPhase::Ready => ui::ExportPhase::Ready,
        LinuxFolderPhase::Sharing => ui::ExportPhase::Sharing,
        LinuxFolderPhase::Stopping => ui::ExportPhase::Stopping,
        LinuxFolderPhase::Stopped => ui::ExportPhase::Stopped,
        LinuxFolderPhase::Failed => ui::ExportPhase::Failed(
            projection
                .issue
                .map(Into::into)
                .unwrap_or(ui::Issue::Unavailable),
        ),
    };
    let closed = projection.io_joined
        && (projection.provider_outputs_settled || projection.deferred_notification.is_some());
    Ok(ui::OwnShare {
        key: host_key(&projection.context),
        name: "Shared folder".into(),
        local_path: projection.selected_path.display().to_string(),
        recipients: audience_summary(projection)?,
        phase,
        cleanup_pending: matches!(
            projection.phase,
            LinuxFolderPhase::Stopping | LinuxFolderPhase::Stopped | LinuxFolderPhase::Failed
        ) && !closed,
        io_joined: projection.io_joined,
        provider_outputs_settled: projection.provider_outputs_settled,
        notification_pending: projection.deferred_notification.is_some(),
        announcement_incomplete: projection.phase == LinuxFolderPhase::Sharing
            && projection.announcement_incomplete,
        stop_available: !closed || projection.phase == LinuxFolderPhase::Sharing,
        manage_access_available: !closed
            && projection.phase == LinuxFolderPhase::Sharing
            && projection.audience.policy_current
            && projection.audience.policy.is_some(),
        additions: None,
        upload_cleanup: None,
    })
}
fn host_key(context: &centeral::service::LinuxFolderContext) -> ui::ShareKey {
    ui::ShareKey {
        export_id: context.export_id.clone(),
        revision: context.revision,
        account_id: context.account.clone(),
        device_id: context.device.clone(),
        app_id: context.app.clone(),
        resource: context.resource.clone(),
        public_key: context.public_key.clone(),
    }
}
fn committed(receipt: &copy::DestinationReceipt, destination: &Path) -> ui::CopyPhase {
    ui::CopyPhase::Committed {
        destination: destination.display().to_string(),
        bytes: receipt.bytes,
        sha256: receipt.sha256.clone(),
    }
}

/// One durable operation prefix per account. The lock and journal survive UI
/// generations. Uncertain admission is retired before another operation begins.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerState {
    version: u16,
    account: String,
    namespace: String,
    sequence: u64,
    pending: bool,
    destination: Option<DestinationIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_upload: Option<HostUploadJournal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outbound_uploads: Vec<OutboundJournal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    local_source_stages: Vec<LocalSourceStage>,
}
/// Recovery evidence only. Never converted into an opened root or session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostUploadJournal {
    #[serde(default, skip_serializing_if = "upload::UploadProfile::is_legacy")]
    profile: upload::UploadProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alternate_profile: Option<upload::UploadProfile>,
    scope: FolderPolicyScope,
    local_path: PathBuf,
    policy: Option<FolderPolicy>,
    policy_revision: Option<u64>,
    recovery_locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_anchor: Option<LinuxUploadRecoveryAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_retirement: Option<LinuxUploadRetirement>,
    consumed: Vec<ConsumedUpload>,
    retired: bool,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsumedUpload {
    #[serde(default, skip_serializing_if = "upload::UploadProfile::is_legacy")]
    profile: upload::UploadProfile,
    session: String,
    peer_account: String,
    receipt: upload::Receipt,
}
// This reconstructs validation evidence only, never a root/session or live approval.
fn retained_upload_approval(
    profile: upload::UploadProfile,
    alternate: Option<upload::UploadProfile>,
) -> std::result::Result<upload::UploadApproval, String> {
    let approval = if alternate.is_some() {
        upload::UploadApproval::with_large_chunks()
    } else {
        upload::UploadApproval::single(profile).map_err(|_| "Invalid additions recovery profile")?
    };
    if approval.base() != profile || approval.alternate() != alternate {
        return Err("Invalid additions recovery alternate profile".into());
    }
    approval
        .validate()
        .map_err(|_| "Invalid additions recovery approval")?;
    Ok(approval)
}
impl HostUploadJournal {
    fn validate(&self, account: &str) -> std::result::Result<(), String> {
        self.scope
            .validate()
            .map_err(|_| "Invalid additions recovery scope")?;
        let approval = retained_upload_approval(self.profile, self.alternate_profile)?;
        if self.scope.account != account
            || !self.local_path.is_absolute()
            || self.consumed.len() > upload::MAX_OPERATIONS
        {
            return Err("Invalid additions recovery identity".into());
        }
        if let Some(policy) = &self.policy {
            policy
                .validate()
                .map_err(|_| "Invalid retained additions policy")?;
        }
        if let Some(anchor) = &self.recovery_anchor {
            anchor.validate()?;
            if anchor.scope != self.scope
                || anchor.approval != approval
                || self.recovery_locator.as_deref() != Some(anchor.staging_name.as_str())
            {
                return Err("Saved empty recovery anchor changed".into());
            }
        }
        if let Some(retirement) = &self.local_retirement {
            retirement.validate()?;
            if self.recovery_anchor.as_ref() != Some(&retirement.anchor)
                || (retirement.phase == LinuxUploadRetirementPhase::CompletedLocal) != self.retired
            {
                return Err("Saved empty recovery retirement changed".into());
            }
        }
        for result in &self.consumed {
            if approval.for_requested(&result.profile).ok() != Some(result.profile) {
                return Err("Retained additions receipt profile changed".into());
            }
            result
                .receipt
                .validate_for(&result.profile)
                .map_err(|_| "Invalid retained additions result")?;
            if !result.receipt.terminal()
                || result.session.is_empty()
                || result.peer_account.len() != 64
            {
                return Err("Invalid retained additions result identity".into());
            }
        }
        Ok(())
    }
    fn key(&self) -> ui::ShareKey {
        ui::ShareKey {
            export_id: self.scope.target.export_id.clone(),
            revision: self.scope.target.export_revision,
            account_id: self.scope.account.clone(),
            device_id: self.scope.device.clone(),
            app_id: self.scope.resource.app_id.clone(),
            resource: self.scope.resource.clone(),
            public_key: self.scope.public_key.clone(),
        }
    }
    fn recovery_row(&self) -> ui::OwnShare {
        ui::OwnShare {
            key: self.key(),
            name: "Shared folder".into(),
            local_path: self.local_path.display().to_string(),
            recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
            phase: ui::ExportPhase::Failed(ui::Issue::Unavailable),
            cleanup_pending: true,
            io_joined: false,
            provider_outputs_settled: false,
            notification_pending: false,
            announcement_incomplete: false,
            stop_available: false,
            manage_access_available: false,
            additions: None,
            upload_cleanup: Some(ui::UploadCleanup {
                storage_entered: false,
                staging_retired: false,
                recovery_locator: self.recovery_locator.clone(),
                retained_receipts: self.consumed.len(),
                cleanup_pending: true,
                retained_recovery: true,
            }),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DestinationIntent {
    identity: copy::CopyIdentity,
    destination: PathBuf,
}
/// A reserved empty filename in the original locked account directory. It is
/// never a source pathname, remote receipt, or authority to resume an upload.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalSourceStage {
    id: String,
    resource: centeral_sdk::protocol::ResourceKey,
    public_key: String,
    host_account: String,
    host_device: String,
    export_id: String,
    export_revision: u64,
    profile: upload::UploadProfile,
    reserved_bytes: u64,
    identity: Option<(u64, u64)>,
}
impl LocalSourceStage {
    fn filename(&self) -> String {
        format!("source-stage-{}.tmp", self.id)
    }
    fn key(&self) -> ui::ShareKey {
        ui::ShareKey {
            export_id: self.export_id.clone(),
            revision: self.export_revision,
            account_id: self.host_account.clone(),
            device_id: self.host_device.clone(),
            app_id: self.resource.app_id.clone(),
            resource: self.resource.clone(),
            public_key: self.public_key.clone(),
        }
    }
    fn validate(&self) -> std::result::Result<(), String> {
        self.profile
            .validate()
            .map_err(|_| "Invalid local source profile")?;
        if self.id.len() != 32
            || !self.id.bytes().all(|v| v.is_ascii_hexdigit())
            || self.resource.app_id != APP
            || self.resource.resource_id.is_empty()
            || self.public_key.len() != 64
            || self.host_account.len() != 64
            || self.host_device.len() != 64
            || self.export_id.is_empty()
            || self.export_revision == 0
            || self.reserved_bytes == 0
            || self.reserved_bytes > self.profile.limits().max_file_bytes
        {
            return Err("Invalid local source cleanup identity".into());
        }
        Ok(())
    }
}
struct Ledger {
    directory: Dir,
    owner: LinuxRecoveryLedgerOwner,
    recovered_completion: Option<LinuxRecoveredUploadCompletion>,
    state: LedgerState,
    // Empty files only: retained until unlink, directory sync and journal retirement.
    source_stage_files: BTreeMap<String, File>,
}
impl Ledger {
    fn idle_for_registration_refresh(&self) -> bool {
        !self.state.pending
            && self.state.destination.is_none()
            && self
                .state
                .host_upload
                .as_ref()
                .is_none_or(|saved| saved.retired)
            && self
                .state
                .outbound_uploads
                .iter()
                .all(OutboundJournal::settled)
            && self.state.local_source_stages.is_empty()
    }
    fn open(path: &Path, account: &str) -> std::result::Result<Self, String> {
        let parent = Dir::open_ambient_dir(
            path.parent().ok_or("Invalid requester directory")?,
            cap_std::ambient_authority(),
        )
        .map_err(|_| "Requester directory unavailable")?;
        let name = path.file_name().ok_or("Invalid requester directory")?;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        match parent.create_dir_with(name, &builder) {
            Ok(()) => sync_directory(&parent)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("Cannot create requester journal".into()),
        }
        let directory = parent
            .open_dir_nofollow(name)
            .map_err(|_| "Requester directory changed")?;
        let mut options = OpenOptions::new();
        options
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .follow(FollowSymlinks::No);
        let lock_file = directory
            .open_with("owner.lock", &options)
            .map_err(|_| "Requester journal unavailable")?
            .into_std();
        // Preserve ordinary empty lock-file initialization; the concrete owner
        // performs the one actual lock acquisition and retains it for all jobs.
        lock_file
            .sync_all()
            .map_err(|_| "Cannot flush requester ownership")?;
        sync_directory(&directory)?;
        drop(lock_file);
        let owner = LinuxRecoveryLedgerOwner::acquire(
            directory
                .try_clone()
                .map_err(|_| "Requester directory unavailable")?,
        )?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let state = match directory.open_with("operations.json", &options) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(32769)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "Requester journal unavailable")?;
                if bytes.len() > 32768 {
                    return Err("Requester journal exceeds bound".into());
                }
                serde_json::from_slice(&bytes).map_err(|_| "Requester journal invalid")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerState {
                version: 1,
                account: account.into(),
                namespace: fresh_id(),
                sequence: 0,
                pending: false,
                destination: None,
                host_upload: None,
                outbound_uploads: Vec::new(),
                local_source_stages: Vec::new(),
            },
            Err(_) => return Err("Requester journal unavailable".into()),
        };
        let mut ledger = Self {
            directory,
            owner,
            recovered_completion: None,
            state,
            source_stage_files: BTreeMap::new(),
        };
        if ledger.state.version != 1
            || ledger.state.account != account
            || !SessionOperationId::valid_namespace(&ledger.state.namespace)
        {
            return Err("Requester journal belongs to another account".into());
        }
        if let Some(saved) = &ledger.state.host_upload {
            saved.validate(account)?;
        }
        if ledger.state.outbound_uploads.len() > upload::MAX_OPERATIONS {
            return Err("Too many retained outbound additions".into());
        }
        for saved in &ledger.state.outbound_uploads {
            saved.validate(account)?;
            if saved.session_operation.namespace != ledger.state.namespace
                || saved.session_operation.sequence > ledger.state.sequence
            {
                return Err("Outbound record belongs to another original operation prefix".into());
            }
        }
        ledger.validate_source_stages()?;
        ledger.save()?;
        // Only a validated CompletedLocal tombstone with current exact ledger
        // barriers recognizes a previous cold completion. Prepared, malformed or
        // mismatched records do not turn a generic retired bit into proof.
        if let Some(retirement) = ledger
            .state
            .host_upload
            .as_ref()
            .and_then(|saved| saved.local_retirement.as_ref())
            .filter(|retirement| retirement.phase == LinuxUploadRetirementPhase::CompletedLocal)
        {
            ledger.recovered_completion = Some(
                ledger
                    .owner
                    .recover_completed_retirement(retirement, &ledger.encoded_sha256()?)?,
            );
        }
        Ok(ledger)
    }
    fn validate_source_stages(&self) -> std::result::Result<(), String> {
        if self.state.local_source_stages.len() > upload::MAX_OPERATIONS {
            return Err("Too many retained local source stages".into());
        }
        let mut reserved = 0u64;
        let mut ids = std::collections::BTreeSet::new();
        for (index, saved) in self.state.local_source_stages.iter().enumerate() {
            saved.validate()?;
            if self.state.local_source_stages[..index]
                .iter()
                .any(|old| old.key() == saved.key())
            {
                return Err("Repeated local source export identity".into());
            }
            if !ids.insert(&saved.id) {
                return Err("Repeated local source identity".into());
            }
            reserved = reserved
                .checked_add(saved.reserved_bytes)
                .ok_or("Local source budget overflow")?;
        }
        if reserved > upload::MAX_RECEIVING_BYTES {
            return Err("Local source budget exceeded".into());
        }
        Ok(())
    }
    fn prepare_source_stage(
        &mut self,
        key: &ui::ShareKey,
        profile: upload::UploadProfile,
        limit: u64,
    ) -> std::result::Result<File, String> {
        if self
            .state
            .local_source_stages
            .iter()
            .any(|saved| saved.key() == *key)
        {
            return Err("Original local source cleanup remains unresolved".into());
        }
        let saved = LocalSourceStage {
            id: fresh_id(),
            resource: key.resource.clone(),
            public_key: key.public_key.clone(),
            host_account: key.account_id.clone(),
            host_device: key.device_id.clone(),
            export_id: key.export_id.clone(),
            export_revision: key.revision,
            profile,
            reserved_bytes: limit,
            identity: None,
        };
        let id = saved.id.clone();
        let name = saved.filename();
        self.state.local_source_stages.push(saved);
        if let Err(error) = self.validate_source_stages() {
            self.state.local_source_stages.pop();
            return Err(error);
        }
        // Keep an ambiguous failed save in memory too. No file or source read
        // occurs before this write-ahead intent is durably acknowledged.
        self.save()?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .follow(FollowSymlinks::No);
        let file = self
            .directory
            .open_with(&name, &options)
            .map_err(|_| "Cannot create private source stage")?;
        let metadata = file.metadata();
        self.source_stage_files.insert(id.clone(), file.into_std());
        let metadata = metadata.map_err(|_| "Private source stage unavailable")?;
        let identity = (metadata.dev(), metadata.ino());
        if !metadata.is_file() || metadata.len() != 0 {
            return Err("Private source stage is not empty".into());
        }
        self.state
            .local_source_stages
            .iter_mut()
            .find(|saved| saved.id == id)
            .ok_or("Original source intent missing")?
            .identity = Some(identity);
        self.save()?;
        // No user source bytes are opened until the anonymous descriptor's name
        // is durably gone and the local intent is retired.
        self.retire_source_stage(&id)?
            .ok_or_else(|| "Original source descriptor missing".into())
    }
    fn retire_source_stage(&mut self, id: &str) -> std::result::Result<Option<File>, String> {
        let mut saved = self
            .state
            .local_source_stages
            .iter()
            .find(|saved| saved.id == id)
            .cloned()
            .ok_or("Original local source intent missing")?;
        saved.validate()?;
        let name = saved.filename();
        match self.directory.symlink_metadata(&name) {
            Ok(named) => {
                // A crash after create but before persisted identity is NOT
                // evidence that an existing filename belongs to this record.
                if saved.identity.is_none()
                    && let Some(held) = self.source_stage_files.get(id)
                {
                    let held = held
                        .metadata()
                        .map_err(|_| "Original local source descriptor unavailable")?;
                    if !held.is_file()
                        || held.len() != 0
                        || !named.is_file()
                        || (
                            std::os::unix::fs::MetadataExt::dev(&held),
                            std::os::unix::fs::MetadataExt::ino(&held),
                        ) != (named.dev(), named.ino())
                    {
                        return Err("Original local source descriptor changed".into());
                    }
                    saved.identity = Some((
                        std::os::unix::fs::MetadataExt::dev(&held),
                        std::os::unix::fs::MetadataExt::ino(&held),
                    ));
                    self.state
                        .local_source_stages
                        .iter_mut()
                        .find(|row| row.id == id)
                        .ok_or("Original local source intent missing")?
                        .identity = saved.identity;
                }
                let expected = saved
                    .identity
                    .ok_or("Local source file identity was not retained")?;
                if !named.is_file() || named.len() != 0 || (named.dev(), named.ino()) != expected {
                    return Err("Original local source file changed".into());
                }
                if let Some(held) = self.source_stage_files.get(id) {
                    let held = held
                        .metadata()
                        .map_err(|_| "Original local source descriptor unavailable")?;
                    if held.len() != 0
                        || (
                            std::os::unix::fs::MetadataExt::dev(&held),
                            std::os::unix::fs::MetadataExt::ino(&held),
                        ) != expected
                    {
                        return Err("Original local source descriptor changed".into());
                    }
                }
                // Also retries an earlier ambiguous identity save before unlink.
                self.save()?;
                self.directory
                    .remove_file(&name)
                    .map_err(|_| "Cannot remove empty local source stage")?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Original local source path unavailable".into()),
        }
        // Absence alone does not prove durability after a previous sync error.
        sync_directory(&self.directory)?;
        let previous = self.state.local_source_stages.clone();
        self.state
            .local_source_stages
            .retain(|saved| saved.id != id);
        if let Err(error) = self.save() {
            self.state.local_source_stages = previous;
            return Err(error);
        }
        Ok(self.source_stage_files.remove(id))
    }
    fn cleanup_source_stages(&mut self) {
        let ids = self
            .state
            .local_source_stages
            .iter()
            .map(|saved| saved.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            // Failure preserves both evidence and any held descriptor. A cold
            // successful result drops only the exact empty local stage handle.
            let _ = self.retire_source_stage(&id);
        }
    }
    fn save(&self) -> std::result::Result<(), String> {
        let encoded = serde_json::to_vec(&self.state).map_err(|_| "Invalid requester operation")?;
        if encoded.len() > 32768 {
            return Err("Requester journal exceeds bound".into());
        }
        let temporary = format!("operations-{}.tmp", fresh_id());
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .follow(FollowSymlinks::No);
        let mut file = self
            .directory
            .open_with(&temporary, &options)
            .map_err(|_| "Cannot retain requester operation")?;
        file.write_all(&encoded)
            .map_err(|_| "Cannot retain requester operation")?;
        file.sync_all()
            .map_err(|_| "Cannot flush requester operation")?;
        self.directory
            .rename(&temporary, &self.directory, "operations.json")
            .map_err(|_| "Cannot commit requester operation")?;
        sync_directory(&self.directory)
    }
    fn cold_upload_pending(&self) -> bool {
        self.state.host_upload.as_ref().is_some_and(|saved| {
            !saved.retired
                || saved.local_retirement.as_ref().is_some_and(|retirement| {
                    self.recovered_completion
                        .as_ref()
                        .is_none_or(|proof| proof.retirement() != retirement)
                })
        })
    }
    fn upload_pending(&self) -> bool {
        self.state
            .host_upload
            .as_ref()
            .is_some_and(|saved| !saved.retired)
    }
    fn begin_upload(
        &mut self,
        policy: &FolderPolicyState,
        path: &Path,
    ) -> std::result::Result<(), String> {
        if self.upload_pending() || policy.scope.account != self.state.account {
            return Err("Original additions recovery remains unresolved".into());
        }
        policy
            .validate()
            .map_err(|_| "Original additions policy unavailable")?;
        let previous = self.state.host_upload.replace(HostUploadJournal {
            profile: upload::UploadProfile::LegacyV1,
            alternate_profile: None,
            scope: policy.scope.clone(),
            local_path: path.to_owned(),
            policy: None,
            policy_revision: None,
            recovery_locator: None,
            recovery_anchor: None,
            local_retirement: None,
            consumed: Vec::new(),
            retired: false,
        });
        if let Err(error) = self.save() {
            self.state.host_upload = previous;
            return Err(error);
        }
        Ok(())
    }
    fn update_upload(&mut self, saved: HostUploadJournal) -> std::result::Result<(), String> {
        if self.state.host_upload.as_ref() == Some(&saved) {
            return Ok(());
        }
        let previous = self.state.host_upload.replace(saved);
        if let Err(error) = self.save() {
            self.state.host_upload = previous;
            return Err(error);
        }
        Ok(())
    }
    fn prepared_upload(
        &mut self,
        reviewed: &LinuxNewFileUploadReview,
    ) -> std::result::Result<(), String> {
        let mut saved = self
            .state
            .host_upload
            .clone()
            .ok_or("Original additions intent missing")?;
        if saved.retired || saved.scope != reviewed.audience.policy.scope {
            return Err("Original additions root changed".into());
        }
        retained_upload_approval(reviewed.profile, reviewed.alternate_profile)?;
        saved.profile = reviewed.profile;
        saved.alternate_profile = reviewed.alternate_profile;
        saved.policy = reviewed.audience.policy.policy.clone();
        saved.policy_revision = Some(reviewed.audience.policy.revision);
        saved.recovery_locator = Some(reviewed.staging_name.clone());
        saved.recovery_anchor = reviewed.recovery_anchor.clone();
        saved.validate(&self.state.account)?;
        self.update_upload(saved)
    }
    fn consume_upload_results(
        &mut self,
        cleanup: &LinuxNewFileUploadCleanup,
    ) -> std::result::Result<(), String> {
        let mut saved = self
            .state
            .host_upload
            .clone()
            .ok_or("Original additions intent missing")?;
        if saved.retired {
            return Err("Original additions already retired".into());
        }
        if let Some(locator) = &cleanup.recovery_locator {
            if saved
                .recovery_locator
                .as_ref()
                .is_some_and(|old| old != locator)
            {
                return Err("Original additions recovery changed".into());
            }
            saved.recovery_locator = Some(locator.clone());
        }
        let approval = retained_upload_approval(saved.profile, saved.alternate_profile)?;
        for receipt in &cleanup.receipts {
            if approval.for_requested(&receipt.profile).ok() != Some(receipt.profile) {
                return Err("Original additions receipt profile changed".into());
            }
            receipt
                .receipt
                .validate_for(&receipt.profile)
                .map_err(|_| "Original additions result invalid")?;
            if receipt.receipt.terminal() {
                if let Some(old) = saved.consumed.iter().find(|old| {
                    old.session == receipt.session
                        && old.peer_account == receipt.peer_account
                        && old.receipt.operation == receipt.receipt.operation
                }) {
                    if old.receipt != receipt.receipt || old.profile != receipt.profile {
                        return Err("Original additions result changed".into());
                    }
                } else {
                    saved.consumed.push(ConsumedUpload {
                        profile: receipt.profile,
                        session: receipt.session.clone(),
                        peer_account: receipt.peer_account.clone(),
                        receipt: receipt.receipt.clone(),
                    });
                }
            }
        }
        saved.validate(&self.state.account)?;
        // No original acknowledgement is sent until this exact result is durable.
        // Failed persistence restores the prior memory image so retries must flush.
        self.update_upload(saved)
    }
    fn finish_upload(
        &mut self,
        cleanup: &LinuxNewFileUploadCleanup,
    ) -> std::result::Result<(), String> {
        if !cleanup.staging_retired || !cleanup.receipts.is_empty() {
            return Err("Original additions staging remains unretired".into());
        }
        let mut saved = self
            .state
            .host_upload
            .clone()
            .ok_or("Original additions intent missing")?;
        saved.retired = true;
        self.update_upload(saved)
    }
    fn retain_destination(&mut self, intent: DestinationIntent) -> std::result::Result<(), String> {
        if self.state.destination.is_some() {
            return Err("Original destination remains unresolved".into());
        }
        self.state.destination = Some(intent);
        self.save()
    }
    fn destination_resolved(&mut self) -> std::result::Result<(), String> {
        let original = self.state.destination.take();
        if let Err(error) = self.save() {
            self.state.destination = original;
            return Err(error);
        }
        Ok(())
    }
    fn pending(&self) -> Option<SessionOperationId> {
        self.state.pending.then(|| SessionOperationId {
            namespace: self.state.namespace.clone(),
            sequence: self.state.sequence,
        })
    }
    fn begin(&mut self) -> std::result::Result<SessionOperationId, String> {
        if self.state.pending {
            return Err("Original session operation is unresolved".into());
        }
        self.state.sequence = self
            .state
            .sequence
            .checked_add(1)
            .ok_or("Session operation sequence exhausted")?;
        self.state.pending = true;
        self.save()?;
        self.pending()
            .ok_or_else(|| "Operation was not retained".into())
    }
    fn retired(&mut self) -> std::result::Result<(), String> {
        self.state.pending = false;
        if let Err(error) = self.save() {
            self.state.pending = true;
            return Err(error);
        }
        Ok(())
    }
}

fn fresh_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}
fn sync_directory(dir: &Dir) -> std::result::Result<(), String> {
    // Capability directories may be O_PATH on Linux. Reopen the same retained
    // directory for reading before flushing; do not reconstruct an ambient path.
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(".", &options)
        .map_err(|_| "Requester directory unavailable")?
        .sync_all()
        .map_err(|_| "Cannot flush requester directory".into())
}

/// Durable outbound evidence is separate from host receipts and saved-copy
/// destinations. It never reconstructs a requester, source, or upload session.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutboundJournal {
    #[serde(default, skip_serializing_if = "upload::UploadProfile::is_legacy")]
    profile: upload::UploadProfile,
    registration: AppRegistrationBinding,
    session_operation: SessionOperationId,
    session: SessionRecord,
    peer: SessionPeerRecord,
    export_id: String,
    export_revision: u64,
    resource: centeral_sdk::protocol::ResourceKey,
    public_key: String,
    operation: u64,
    intent: upload::Intent,
    receipt: Option<upload::Receipt>,
    not_admitted: bool,
    forgotten: bool,
    session_retired: bool,
}
impl OutboundJournal {
    fn context(&self) -> upload::Context {
        upload::Context {
            registration: self.registration.clone(),
            session: self.session.clone(),
            peer: self.peer.clone(),
            export_id: self.export_id.clone(),
            export_revision: self.export_revision,
        }
    }
    fn key(&self) -> ui::ShareKey {
        ui::ShareKey {
            export_id: self.export_id.clone(),
            revision: self.export_revision,
            account_id: self.peer.account_public_key.clone(),
            device_id: self.peer.device_id.clone(),
            app_id: self.resource.app_id.clone(),
            resource: self.resource.clone(),
            public_key: self.public_key.clone(),
        }
    }
    fn settled(&self) -> bool {
        self.session_retired && (self.not_admitted || self.forgotten)
    }
    fn validate(&self, account: &str) -> std::result::Result<(), String> {
        self.context()
            .validate_for(&self.profile)
            .map_err(|_| "Invalid outbound recovery context")?;
        self.intent
            .validate_for(&self.profile)
            .map_err(|_| "Invalid outbound recovery intent")?;
        if self.registration.account_public_key != account
            || self.operation == 0
            || self.operation == u64::MAX
            || self.resource.app_id != APP
            || self.public_key.len() != 64
            || !SessionOperationId::valid_namespace(&self.session_operation.namespace)
            || self.session_operation.sequence == 0
        {
            return Err("Invalid outbound recovery identity".into());
        }
        if let Some(receipt) = &self.receipt {
            receipt
                .validate_for(&self.profile)
                .map_err(|_| "Invalid outbound recovery receipt")?;
            if receipt.operation != self.operation || receipt.intent != self.intent {
                return Err("Outbound recovery receipt belongs to another operation".into());
            }
        }
        if self.forgotten && !self.receipt.as_ref().is_some_and(upload::Receipt::terminal) {
            return Err("Outbound acknowledgement lacks an exact terminal receipt".into());
        }
        if self.not_admitted && self.receipt.is_some() {
            return Err("Outbound no-admission proof conflicts with a receipt".into());
        }
        Ok(())
    }
}
impl Ledger {
    fn outbound_for(&self, session: &str, operation: u64) -> Option<&OutboundJournal> {
        self.state
            .outbound_uploads
            .iter()
            .find(|r| r.session.id == session && r.operation == operation)
    }
    fn retain_outbound(&mut self, saved: OutboundJournal) -> std::result::Result<(), String> {
        saved.validate(&self.state.account)?;
        let previous = self.state.outbound_uploads.clone();
        self.state.outbound_uploads.retain(|r| !r.settled());
        if self.state.outbound_uploads.len() >= upload::MAX_OPERATIONS
            || self
                .state
                .outbound_uploads
                .iter()
                .any(|r| r.key() == saved.key())
        {
            self.state.outbound_uploads = previous;
            return Err("Original file addition recovery remains unresolved".into());
        }
        self.state.outbound_uploads.push(saved);
        if let Err(error) = self.save() {
            self.state.outbound_uploads = previous;
            return Err(error);
        }
        Ok(())
    }
    fn update_outbound(
        &mut self,
        session: &str,
        operation: u64,
        update: impl FnOnce(&mut OutboundJournal) -> std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        let previous = self.state.outbound_uploads.clone();
        let saved = self
            .state
            .outbound_uploads
            .iter_mut()
            .find(|r| r.session.id == session && r.operation == operation)
            .ok_or("Original outbound intent missing")?;
        if let Err(error) = update(saved).and_then(|_| saved.validate(&self.state.account)) {
            self.state.outbound_uploads = previous;
            return Err(error);
        }
        if let Err(error) = self.save() {
            self.state.outbound_uploads = previous;
            return Err(error);
        }
        Ok(())
    }
    fn retain_outbound_receipt(
        &mut self,
        session: &str,
        receipt: &upload::Receipt,
    ) -> std::result::Result<(), String> {
        self.update_outbound(session, receipt.operation, |saved| {
            if saved.intent != receipt.intent
                || saved.not_admitted
                || saved
                    .receipt
                    .as_ref()
                    .is_some_and(|old| old.terminal() && old != receipt)
            {
                return Err("Original outbound receipt changed".into());
            }
            saved.receipt = Some(receipt.clone());
            Ok(())
        })
    }
}
fn add_file_issue(issue: ui::Issue) -> ui::AddFileIssue {
    match issue {
        ui::Issue::PermissionLost => ui::AddFileIssue::PermissionLost,
        ui::Issue::Changed | ui::Issue::RegistrationChanged => ui::AddFileIssue::Changed,
        ui::Issue::Unavailable => ui::AddFileIssue::Unavailable,
        _ => ui::AddFileIssue::Io,
    }
}
fn upload_failure(code: upload::Failure) -> ui::AddFileIssue {
    match code {
        upload::Failure::PermissionLost => ui::AddFileIssue::PermissionLost,
        upload::Failure::Changed | upload::Failure::Invalid => ui::AddFileIssue::Changed,
        upload::Failure::Capacity => ui::AddFileIssue::Capacity,
        upload::Failure::Unavailable => ui::AddFileIssue::Unavailable,
    }
}
fn receipt_phase(receipt: &upload::Receipt) -> ui::AddFilePhase {
    match receipt.phase {
        upload::Phase::Committed => ui::AddFilePhase::Added {
            bytes: receipt.bytes,
        },
        upload::Phase::Cancelled => ui::AddFilePhase::Cancelled,
        upload::Phase::Conflict => ui::AddFilePhase::Conflict,
        upload::Phase::Receiving => ui::AddFilePhase::Sending {
            bytes: receipt.bytes,
            total: receipt.intent.size,
        },
        upload::Phase::RecoveryRequired => ui::AddFilePhase::RecoveryRequired,
    }
}
impl Actor {
    fn upload_cancelled(&self, id: OpaqueId, key: &ui::ShareKey) -> bool {
        self.controller.stopping.load(Ordering::Acquire)
            || self
                .controller
                .cancelled_upload
                .lock()
                .map_or(true, |cancelled| {
                    cancelled
                        .as_ref()
                        .is_some_and(|(current, share)| *current == id && share == key)
                })
    }
    fn upload_original(&self, id: OpaqueId, key: &ui::ShareKey) -> Result<&OutboundOwner> {
        self.outbound
            .as_ref()
            .filter(|owner| owner.id == id && owner.key == *key)
            .ok_or(ui::Issue::Changed)
    }
    fn upload_view(&self, id: OpaqueId, change: impl FnOnce(&mut ui::AddFile)) {
        self.controller.publish(|p| {
            if let ui::Screen::AddFile(row) = &mut p.screen
                && row.id == id
            {
                change(row);
            }
        });
    }
    fn publish_outbound_recovery(&mut self) {
        let mut rows = self
            .ledger
            .as_ref()
            .map(|l| {
                l.state
                    .outbound_uploads
                    .iter()
                    .filter(|r| !r.settled())
                    .map(|r| ui::AdditionRecovery {
                        key: r.key(),
                        name: r.intent.name.clone(),
                        size: r.intent.size,
                        committed: r
                            .receipt
                            .as_ref()
                            .is_some_and(|receipt| receipt.phase == upload::Phase::Committed),
                        local_source_cleanup: false,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.outbound_retained = !rows.is_empty();
        self.local_source_retained = self
            .ledger
            .as_ref()
            .is_some_and(|l| !l.state.local_source_stages.is_empty());
        if let Some(ledger) = &self.ledger {
            rows.extend(ledger.state.local_source_stages.iter().map(|saved| {
                ui::AdditionRecovery {
                    key: saved.key(),
                    name: "Temporary file cleanup".into(),
                    size: 0,
                    committed: false,
                    local_source_cleanup: true,
                }
            }));
        }
        self.controller.publish(|p| p.addition_recovery = rows);
    }
    fn cleanup_local_sources(&mut self) {
        if let Some(ledger) = &mut self.ledger {
            ledger.cleanup_source_stages();
        }
        self.publish_outbound_recovery();
    }
    async fn check_additions(&mut self, key: ui::ShareKey) -> Result<()> {
        let ui::Screen::AddFile(shown) = self.controller.snapshot().screen else {
            return Err(ui::Issue::Changed);
        };
        if shown.key != key
            || self.browser.is_some()
            || self.worker.is_some()
            || self.outbound.is_some()
            || self.ledger.as_ref().is_none_or(|l| {
                l.state.pending
                    || l.state
                        .outbound_uploads
                        .iter()
                        .any(|r| !r.settled() && r.key() == key)
                    || l.state.local_source_stages.iter().any(|r| r.key() == key)
            })
        {
            self.controller.publish(|p| p.screen = ui::Screen::Overview);
            return Err(ui::Issue::Unavailable);
        }
        let id = shown.id;
        let result = self.open_additions(id, key.clone()).await;
        if let Err(issue) = result {
            // No Begin is possible on this route. Capabilities/List are readonly.
            let retired = self.finish_upload_session(id, false).await;
            let cancelled = self.upload_cancelled(id, &key);
            self.upload_view(id, |row| {
                row.phase = if cancelled {
                    ui::AddFilePhase::Cancelled
                } else {
                    ui::AddFilePhase::Failed(add_file_issue(issue))
                };
                row.choose_available = false;
                row.add_available = false;
                row.get_available = false;
                row.cancel_available = false;
                row.close_available = retired.is_ok();
                row.cleanup_pending = retired.is_err();
            });
            retired?;
        }
        Ok(())
    }
    async fn open_additions(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        let handle = self
            .available
            .iter()
            .find(|h| h.key() == key)
            .cloned()
            .ok_or(ui::Issue::Changed)?;
        handle.validate()?;
        // Discovery selects an explicit profile before the one original Open. It confers
        // no write authority; live Capabilities below must match this profile.
        let offers = self
            .client
            .folder_upload_offers_with_large_chunks()
            .await
            .map_err(unavailable)?;
        let mut matching = offers.into_iter().filter(|offer| {
            offer.resource == handle.resource && offer.descriptor == handle.descriptor
        });
        let profile = match matching.next() {
            Some(offer) => {
                offer.validate().map_err(|_| ui::Issue::Changed)?;
                if matching.next().is_some() {
                    return Err(ui::Issue::Changed);
                }
                offer.profile
            }
            None => upload::UploadProfile::LegacyV1,
        };
        self.check_context().await?;
        let operation = self
            .ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .begin()
            .map_err(unavailable)?;
        let target = if key.account_id == self.context.account_id {
            Target::device(key.device_id.clone())
        } else {
            Target::account_device(key.account_id.clone(), key.device_id.clone())
        };
        let mut metadata = BTreeMap::from([
            (
                "centeral.live_folder.export_id".into(),
                key.export_id.clone(),
            ),
            (
                "centeral.live_folder.export_revision".into(),
                key.revision.to_string(),
            ),
        ]);
        profile
            .bind_metadata(&mut metadata)
            .map_err(|_| ui::Issue::Changed)?;
        let before = self
            .client
            .poll_events(0, 512)
            .await
            .map_err(unavailable)?
            .last()
            .map_or(0, |e| e.sequence);
        if self.upload_cancelled(id, &key) {
            return Err(ui::Issue::Cancelled);
        }
        let session = self
            .client
            .open_session_idempotent(
                operation.clone(),
                target,
                profile.protocol(),
                SessionTransport::ReliableStream,
                metadata,
            )
            .await
            .map_err(unavailable)?;
        let opened = self.await_open(&session.id, before).await?;
        let Event::SessionChanged(session) = &opened.event else {
            return Err(ui::Issue::Changed);
        };
        let peer = self
            .client
            .session_peer(&session.id)
            .await
            .map_err(unavailable)?;
        if peer.account_public_key != key.account_id
            || peer.device_id != key.device_id
            || !peer.initiated_by_local
        {
            return Err(ui::Issue::Changed);
        }
        let context = upload::Context {
            registration: self.registration.clone().ok_or(ui::Issue::Unavailable)?,
            session: session.clone(),
            peer,
            export_id: key.export_id.clone(),
            export_revision: key.revision,
        };
        context.validate_for(&profile).map_err(unavailable)?;
        {
            let mut stops = self.controller.stops.lock().map_err(unavailable)?;
            stops.upload_session = Some((self.client.clone(), context.clone()));
            stops.upload_close_started = false;
        }
        let requester = upload::UploadRequester::adopt_for(
            self.context.endpoint.clone(),
            context.clone(),
            opened,
            profile,
        )
        .await
        .map_err(unavailable)?;
        self.outbound = Some(OutboundOwner {
            id,
            key: key.clone(),
            requester: Some(requester),
            context,
            operation,
            directory: wire::ROOT_HANDLE.into(),
            max_file_bytes: 0,
            profile,
            source: None,
            confirmation: None,
            intent: None,
            expected_operation: None,
            last_receipt: None,
            known_not_admitted: false,
        });
        if self.upload_cancelled(id, &key) {
            return Err(ui::Issue::Cancelled);
        }
        let (max_file_bytes, _) = self.upload_capabilities().await?;
        let requester = self
            .outbound
            .as_mut()
            .and_then(|o| o.requester.as_mut())
            .ok_or(ui::Issue::Unavailable)?;
        let response = requester
            .request(
                upload::Command::List {
                    parent: wire::ROOT_HANDLE.into(),
                    cursor: None,
                },
                REQUEST_WAIT,
            )
            .await
            .map_err(unavailable)?;
        match response.reply {
            upload::Reply::Directory {
                page: wire::FolderReadResult::Entries { .. },
            } => {}
            upload::Reply::Failed {
                code: upload::Failure::PermissionLost,
            } => return Err(ui::Issue::PermissionLost),
            _ => return Err(ui::Issue::Unavailable),
        }
        self.check_context().await?;
        if self.upload_cancelled(id, &key) {
            return Err(ui::Issue::Cancelled);
        }
        let owner = self.outbound.as_mut().ok_or(ui::Issue::Changed)?;
        owner.max_file_bytes = max_file_bytes;
        self.upload_view(id, |row| {
            row.directory = Some(wire::ROOT_HANDLE.into());
            row.max_file_bytes = max_file_bytes;
            row.phase = ui::AddFilePhase::Ready;
            row.choose_available = true;
            row.cancel_available = true;
            row.close_available = false;
            row.cleanup_pending = false;
        });
        Ok(())
    }
    async fn upload_capabilities(&mut self) -> Result<(u64, u32)> {
        let requester = self
            .outbound
            .as_mut()
            .and_then(|o| o.requester.as_mut())
            .ok_or(ui::Issue::Unavailable)?;
        match requester
            .request(upload::Command::Capabilities, REQUEST_WAIT)
            .await
            .map_err(unavailable)?
            .reply
        {
            upload::Reply::Capabilities {
                max_file_bytes,
                max_chunk_bytes,
                new_file_only: true,
            } if max_file_bytes == requester.profile().limits().max_file_bytes
                && max_chunk_bytes == requester.profile().limits().max_chunk_bytes =>
            {
                Ok((max_file_bytes, max_chunk_bytes))
            }
            upload::Reply::Failed {
                code: upload::Failure::PermissionLost,
            } => Err(ui::Issue::PermissionLost),
            _ => Err(ui::Issue::Unavailable),
        }
    }
    async fn choose_upload(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        if self.upload_original(id, &key)?.source.is_some() {
            return Err(ui::Issue::Changed);
        }
        let selected = self.controller.select_upload_source().await;
        if self.upload_cancelled(id, &key) {
            return self.cancel_upload(id, key).await;
        }
        self.check_context().await?;
        let selected = match selected {
            Ok(Some(path)) => path,
            Ok(None) => {
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::Ready;
                    r.choose_available = true;
                });
                return Ok(());
            }
            Err(issue) => {
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::Failed(add_file_issue(issue));
                    r.cancel_available = true;
                });
                return Ok(());
            }
        };
        let name = selected
            .file_name()
            .and_then(|v| v.to_str())
            .filter(|s| upload::valid_name(s))
            .ok_or(ui::Issue::Changed)?
            .to_owned();
        let original = self.upload_original(id, &key)?;
        let (limit, profile) = (original.max_file_bytes, original.profile);
        let detached = self
            .ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .prepare_source_stage(&key, profile, limit);
        let stage = match detached.and_then(|file| {
            uploader::SourceStage::from_anonymous(file)
                .map_err(|_| "Private source descriptor unavailable".to_owned())
        }) {
            Ok(stage) => stage,
            Err(_) => {
                self.publish_outbound_recovery();
                self.upload_view(id, |row| {
                    row.phase = ui::AddFilePhase::Failed(ui::AddFileIssue::Io);
                    row.choose_available = false;
                    row.add_available = false;
                    row.cancel_available = true;
                    row.cleanup_pending = true;
                });
                return Ok(());
            }
        };
        let worker = self.controller.start_upload_work(id, &key, |stops| {
            let worker = uploader::SourceWorker::start(selected.clone(), stage, profile, limit);
            stops.upload = Some(worker.stop_handle());
            Ok(worker)
        })?;
        let Some(worker) = worker else {
            return self.cancel_upload(id, key).await;
        };
        self.source_worker = Some(worker);
        self.upload_view(id, |r| {
            r.phase = ui::AddFilePhase::Capturing;
            r.cleanup_pending = true;
        });
        let captured = loop {
            let result = self
                .source_worker
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .join(JOIN_POLL)
                .await;
            match result {
                Ok(Some(result)) => {
                    self.source_worker = None;
                    break result;
                }
                Ok(None) => {}
                Err(_) => {
                    self.source_worker = None;
                    self.controller.stops.lock().map_err(unavailable)?.upload = None;
                    self.errors.push(
                        "File capture task ended unexpectedly; no upload Begin was sent".into(),
                    );
                    self.upload_view(id, |r| {
                        r.phase = ui::AddFilePhase::Failed(ui::AddFileIssue::Io);
                        r.cleanup_pending = false;
                        r.cancel_available = true;
                    });
                    return Ok(());
                }
            }
        };
        self.controller.stops.lock().map_err(unavailable)?.upload = None;
        if self.upload_cancelled(id, &key) {
            return self.cancel_upload(id, key).await;
        }
        self.check_context().await?;
        let source = match captured {
            Ok(source) => source,
            Err(issue) => {
                let issue = match issue {
                    uploader::SourceIssue::TooLarge => ui::AddFileIssue::Capacity,
                    uploader::SourceIssue::Changed => ui::AddFileIssue::Changed,
                    _ => ui::AddFileIssue::Io,
                };
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::Failed(issue);
                    r.cleanup_pending = false;
                    r.cancel_available = true;
                });
                return Ok(());
            }
        };
        if source.profile() != &profile {
            return Err(ui::Issue::Changed);
        }
        let presentation = ui::AddFileSource {
            name,
            display_path: selected.display().to_string(),
            size: source.size(),
            sha256: source.sha256().to_owned(),
        };
        let confirmation = OpaqueId::new();
        let owner = self.outbound.as_mut().ok_or(ui::Issue::Changed)?;
        owner.intent = Some(
            source
                .intent(owner.directory.clone(), presentation.name.clone())
                .map_err(|_| ui::Issue::Changed)?,
        );
        owner.source = Some(source);
        owner.confirmation = Some(confirmation);
        self.upload_view(id, |r| {
            r.phase = ui::AddFilePhase::Ready;
            r.source = Some(presentation);
            r.confirmation = Some(confirmation);
            r.add_available = true;
            r.cancel_available = true;
            r.cleanup_pending = false;
        });
        Ok(())
    }
    async fn add_file(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
        confirmation: OpaqueId,
    ) -> Result<()> {
        let owner = self.upload_original(id, &key)?;
        if owner.confirmation != Some(confirmation)
            || owner.source.is_none()
            || owner.expected_operation.is_some()
            || self.upload_cancelled(id, &key)
        {
            return Err(ui::Issue::Changed);
        }
        let (limit, chunk) = self.upload_capabilities().await?;
        self.check_context().await?;
        if self.upload_cancelled(id, &key) {
            return self.cancel_upload(id, key).await;
        }
        let owner = self.outbound.as_mut().ok_or(ui::Issue::Changed)?;
        let intent = owner.intent.clone().ok_or(ui::Issue::Changed)?;
        if intent.size > limit {
            return Err(ui::Issue::Unavailable);
        }
        let requester = owner.requester.as_ref().ok_or(ui::Issue::Unavailable)?;
        let operation = requester
            .next_request_id()
            .map_err(|_| ui::Issue::Changed)?;
        if requester.uncertain_operation().is_some() {
            return Err(ui::Issue::Changed);
        }
        let saved = OutboundJournal {
            profile: owner.profile,
            registration: owner.context.registration.clone(),
            session_operation: owner.operation.clone(),
            session: owner.context.session.clone(),
            peer: owner.context.peer.clone(),
            export_id: key.export_id.clone(),
            export_revision: key.revision,
            resource: key.resource.clone(),
            public_key: key.public_key.clone(),
            operation,
            intent: intent.clone(),
            receipt: None,
            not_admitted: false,
            forgotten: false,
            session_retired: false,
        };
        // The exact next Begin identity is durable before moving the only requester.
        self.ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .retain_outbound(saved)
            .map_err(unavailable)?;
        owner.expected_operation = Some(operation);
        owner.confirmation = None;
        let worker = self.controller.start_upload_work(id, &key, |stops| {
            let requester = owner.requester.take().ok_or(ui::Issue::Unavailable)?;
            let source = owner.source.take().ok_or(ui::Issue::Changed)?;
            let worker = uploader::UploadWorker::start(
                requester,
                source,
                intent,
                operation,
                chunk,
                REQUEST_WAIT,
            );
            stops.upload = Some(worker.stop_handle());
            Ok(worker)
        })?;
        let Some(worker) = worker else {
            // Cancellation won after the write-ahead save, but before Begin.
            // Keep that exact proof if its second durable save needs a retry.
            owner.known_not_admitted = true;
            owner.source = None;
            return self.cancel_upload(id, key).await;
        };
        self.upload_worker = Some(worker);
        self.drain_upload_worker().await?;
        if self.upload_cancelled(id, &key) {
            self.get_upload(id, key, true).await?;
        }
        Ok(())
    }
    async fn drain_upload_worker(&mut self) -> Result<()> {
        let Some(owner) = self.outbound.as_ref() else {
            return Ok(());
        };
        let id = owner.id;
        if self.upload_worker.is_none() {
            return Ok(());
        }
        let outcome = loop {
            let worker = self.upload_worker.as_mut().ok_or(ui::Issue::Unavailable)?;
            if let Some(receipt) = worker.progress() {
                self.upload_view(id, |r| {
                    if !matches!(r.phase, ui::AddFilePhase::Cancelling) {
                        r.phase = if receipt.phase == upload::Phase::Receiving {
                            receipt_phase(&receipt)
                        } else {
                            ui::AddFilePhase::Verifying
                        };
                    }
                });
            }
            let result = self
                .upload_worker
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .join(JOIN_POLL)
                .await;
            match result {
                Ok(Some(outcome)) => {
                    self.upload_worker = None;
                    break outcome;
                }
                Ok(None) => {}
                Err(_) => {
                    self.upload_worker = None;
                    self.controller.stops.lock().map_err(unavailable)?.upload = None;
                    self.errors.push(
                        "File addition task ended unexpectedly; original result remains retained"
                            .into(),
                    );
                    self.upload_view(id, |r| {
                        r.phase = ui::AddFilePhase::RecoveryRequired;
                        r.get_available = false;
                        r.cancel_available = false;
                        r.close_available = true;
                        r.cleanup_pending = true;
                    });
                    return Ok(());
                }
            }
        };
        self.controller.stops.lock().map_err(unavailable)?.upload = None;
        let owner = self.outbound.as_mut().ok_or(ui::Issue::Changed)?;
        if owner.expected_operation != Some(outcome.operation)
            || owner.intent.as_ref() != Some(&outcome.intent)
            || owner.context != *outcome.requester.context()
            || owner.profile != *outcome.requester.profile()
        {
            self.ownership_uncertain = true;
            return Err(ui::Issue::Changed);
        }
        let session = owner.context.session.id.clone();
        owner.requester = Some(outcome.requester);
        match outcome.result {
            Ok(receipt) => self.finish_upload_receipt(id, receipt).await?,
            Err(uploader::UploadIssue::NotDispatched) => {
                self.outbound
                    .as_mut()
                    .ok_or(ui::Issue::Changed)?
                    .known_not_admitted = true;
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .update_outbound(&session, outcome.operation, |saved| {
                        saved.not_admitted = true;
                        Ok(())
                    })
                    .map_err(unavailable)?;
                let cancelled = self
                    .outbound
                    .as_ref()
                    .is_some_and(|owner| self.upload_cancelled(id, &owner.key));
                self.upload_view(id, |r| {
                    r.phase = if cancelled {
                        ui::AddFilePhase::Cancelled
                    } else {
                        ui::AddFilePhase::Failed(ui::AddFileIssue::Changed)
                    };
                    r.cancel_available = false;
                    r.close_available = true;
                    r.cleanup_pending = false;
                });
            }
            Err(uploader::UploadIssue::NotAdmitted { operation, code })
                if operation == outcome.operation =>
            {
                self.outbound
                    .as_mut()
                    .ok_or(ui::Issue::Changed)?
                    .known_not_admitted = true;
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .update_outbound(&session, operation, |saved| {
                        saved.not_admitted = true;
                        Ok(())
                    })
                    .map_err(unavailable)?;
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::Failed(upload_failure(code));
                    r.cancel_available = false;
                    r.close_available = true;
                    r.cleanup_pending = false;
                });
            }
            Err(_) => {
                if let Some(receipt) = outcome.last_receipt {
                    self.ledger
                        .as_mut()
                        .ok_or(ui::Issue::Unavailable)?
                        .retain_outbound_receipt(&session, &receipt)
                        .map_err(unavailable)?;
                }
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::RecoveryRequired;
                    r.get_available = true;
                    r.cancel_available = true;
                    r.close_available = true;
                    r.cleanup_pending = true;
                });
            }
        }
        Ok(())
    }
    async fn finish_upload_receipt(
        &mut self,
        id: OpaqueId,
        receipt: upload::Receipt,
    ) -> Result<()> {
        let owner = self
            .outbound
            .as_mut()
            .filter(|o| o.id == id)
            .ok_or(ui::Issue::Changed)?;
        if owner.expected_operation != Some(receipt.operation)
            || owner.intent.as_ref() != Some(&receipt.intent)
        {
            return Err(ui::Issue::Changed);
        }
        let session = owner.context.session.id.clone();
        // Persistence errors keep the exact received proof in the original owner
        // for a retry; they cannot turn an already known result into fresh work.
        owner.last_receipt = Some(receipt.clone());
        self.ledger
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .retain_outbound_receipt(&session, &receipt)
            .map_err(unavailable)?;
        if receipt.terminal() {
            // Durable exact consumption precedes normal protocol acknowledgement.
            let response = owner
                .requester
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .request(
                    upload::Command::Forget {
                        receipt: receipt.clone(),
                    },
                    REQUEST_WAIT,
                )
                .await;
            let forgotten = matches!(response, Ok(upload::Response { reply: upload::Reply::Forgotten { operation }, .. }) if operation == receipt.operation);
            if forgotten {
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .update_outbound(&session, receipt.operation, |saved| {
                        saved.forgotten = true;
                        Ok(())
                    })
                    .map_err(unavailable)?;
            }
            self.upload_view(id, |r| {
                r.phase = receipt_phase(&receipt);
                r.get_available = !forgotten;
                r.cancel_available = false;
                r.close_available = true;
                r.cleanup_pending = !forgotten;
            });
        } else {
            self.upload_view(id, |r| {
                r.phase = receipt_phase(&receipt);
                r.get_available = true;
                r.cancel_available = true;
                r.close_available = true;
                r.cleanup_pending = true;
            });
        }
        Ok(())
    }
    async fn get_upload(&mut self, id: OpaqueId, key: ui::ShareKey, cancel: bool) -> Result<()> {
        let owner = self.upload_original(id, &key)?;
        let Some(operation) = owner.expected_operation else {
            return self.finish_upload_session(id, false).await;
        };
        let known_not_admitted = owner.known_not_admitted;
        let known_receipt = owner.last_receipt.clone().filter(upload::Receipt::terminal);
        let session = owner.context.session.id.clone();
        if known_not_admitted {
            self.ledger
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .update_outbound(&session, operation, |saved| {
                    saved.not_admitted = true;
                    Ok(())
                })
                .map_err(unavailable)?;
        } else if let Some(receipt) = known_receipt {
            let forgotten = self
                .ledger
                .as_ref()
                .and_then(|l| l.outbound_for(&session, operation))
                .is_some_and(|saved| saved.forgotten);
            if !forgotten {
                return self.finish_upload_receipt(id, receipt).await;
            }
        }
        let owner = self.upload_original(id, &key)?;
        let saved = self
            .ledger
            .as_ref()
            .and_then(|l| l.outbound_for(&owner.context.session.id, operation))
            .cloned()
            .ok_or(ui::Issue::Unavailable)?;
        if saved.not_admitted || saved.forgotten {
            self.upload_view(id, |r| {
                r.phase = saved
                    .receipt
                    .as_ref()
                    .map_or(ui::AddFilePhase::Cancelled, receipt_phase);
                r.get_available = false;
                r.cancel_available = false;
                r.close_available = true;
                r.cleanup_pending = false;
            });
            return Ok(());
        }
        if self
            .outbound
            .as_ref()
            .is_none_or(|owner| owner.requester.is_none())
        {
            self.upload_view(id, |r| {
                r.phase = ui::AddFilePhase::RecoveryRequired;
                r.get_available = false;
                r.cancel_available = false;
                r.close_available = true;
                r.cleanup_pending = true;
            });
            return Ok(());
        }
        if let Some(receipt) = saved.receipt.filter(upload::Receipt::terminal) {
            return self.finish_upload_receipt(id, receipt).await;
        }
        let command = if cancel {
            upload::Command::Cancel { operation }
        } else {
            upload::Command::Get { operation }
        };
        let response = self
            .outbound
            .as_mut()
            .and_then(|o| o.requester.as_mut())
            .ok_or(ui::Issue::Unavailable)?
            .request(command, REQUEST_WAIT)
            .await;
        match response {
            Ok(upload::Response {
                reply: upload::Reply::State { receipt },
                ..
            }) => self.finish_upload_receipt(id, receipt).await,
            Ok(upload::Response {
                reply:
                    upload::Reply::NotAdmitted {
                        operation: exact,
                        code,
                    },
                ..
            }) if exact == operation => {
                self.ledger
                    .as_mut()
                    .ok_or(ui::Issue::Unavailable)?
                    .update_outbound(&saved.session.id, operation, |r| {
                        r.not_admitted = true;
                        Ok(())
                    })
                    .map_err(unavailable)?;
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::Failed(upload_failure(code));
                    r.get_available = false;
                    r.cancel_available = false;
                    r.close_available = true;
                    r.cleanup_pending = false;
                });
                Ok(())
            }
            _ => {
                self.upload_view(id, |r| {
                    r.phase = ui::AddFilePhase::RecoveryRequired;
                    r.get_available = true;
                    r.cancel_available = true;
                    r.close_available = true;
                    r.cleanup_pending = true;
                });
                Ok(())
            }
        }
    }
    fn upload_settlement_error(&self, id: OpaqueId, key: &ui::ShareKey, issue: ui::Issue) {
        // The admitted cancellation attempt has finished. Its exact cleanup may
        // be retried, while all source/Begin admission stays closed.
        if let Ok(mut cancelled) = self.controller.cancelled_upload.lock()
            && cancelled
                .as_ref()
                .is_some_and(|(current, original)| *current == id && original == key)
        {
            *cancelled = None;
        }
        let joined = self.source_worker.is_none()
            && self.upload_worker.is_none()
            && !self.ownership_uncertain;
        let can_get = joined
            && self.outbound.as_ref().is_some_and(|owner| {
                owner.id == id && owner.expected_operation.is_some() && owner.requester.is_some()
            });
        self.upload_view(id, |r| {
            r.phase = if can_get
                || self
                    .outbound
                    .as_ref()
                    .is_some_and(|o| o.expected_operation.is_some())
            {
                ui::AddFilePhase::RecoveryRequired
            } else {
                ui::AddFilePhase::Failed(add_file_issue(issue))
            };
            r.choose_available = false;
            r.add_available = false;
            r.cancel_available = false;
            r.get_available = can_get;
            r.close_available = joined;
            r.cleanup_pending = true;
        });
    }
    async fn cancel_upload(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        if let Err(issue) = self.cancel_upload_once(id, key.clone()).await {
            self.upload_settlement_error(id, &key, issue);
        }
        Ok(())
    }
    async fn cancel_upload_once(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        if self.outbound.is_none() {
            // A completed nonmutating check can already have retired this owner.
            if matches!(self.controller.snapshot().screen, ui::Screen::AddFile(ref r) if r.id == id && r.key == key && r.close_available)
            {
                return self.finish_upload_session(id, true).await;
            }
            return Err(ui::Issue::Changed);
        }
        self.upload_original(id, &key)?;
        if let Some(stop) = self
            .controller
            .stops
            .lock()
            .map_err(unavailable)?
            .upload
            .as_ref()
        {
            stop.request_stop();
        }
        self.join_upload_source().await?;
        self.drain_upload_worker().await?;
        self.get_upload(id, key, true).await?;
        self.finish_upload_session(id, true).await
    }
    async fn close_upload(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        if let Err(issue) = self.close_upload_once(id, key.clone()).await {
            self.upload_settlement_error(id, &key, issue);
        }
        Ok(())
    }
    async fn close_upload_once(&mut self, id: OpaqueId, key: ui::ShareKey) -> Result<()> {
        if self.outbound.is_some() {
            self.upload_original(id, &key)?;
        } else if !matches!(self.controller.snapshot().screen, ui::Screen::AddFile(ref r) if r.id == id && r.key == key)
        {
            return Err(ui::Issue::Changed);
        }
        self.join_upload_source().await?;
        self.drain_upload_worker().await?;
        if self.outbound.is_some() {
            // Preserve/retry any already received exact proof before ordinary
            // close; an unavailable Get still leaves the original durable debt.
            let _ = self.get_upload(id, key, false).await;
        }
        self.finish_upload_session(id, true).await
    }
    async fn join_upload_source(&mut self) -> Result<()> {
        if let Some(worker) = &mut self.source_worker {
            worker.stop_handle().request_stop();
            match worker.join(JOIN_POLL).await {
                Ok(Some(_)) => {
                    self.source_worker = None;
                }
                Ok(None) => return Err(ui::Issue::Unavailable),
                Err(_) => {
                    self.source_worker = None;
                    self.errors.push(
                        "File capture task joined with an error; no source bytes were admitted"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }
    async fn finish_upload_session(
        &mut self,
        id: OpaqueId,
        return_to_overview: bool,
    ) -> Result<()> {
        if self.source_worker.is_some() || self.upload_worker.is_some() || self.ownership_uncertain
        {
            return Err(ui::Issue::Unavailable);
        }
        let identity = self.outbound.as_ref().filter(|o| o.id == id).and_then(|o| {
            o.expected_operation
                .map(|operation| (o.context.session.id.clone(), operation))
        });
        self.settle_session().await?;
        let jobs = self.controller.retire_upload_close_registration()?;
        self.join_registered_close_jobs(jobs).await?;
        if let Some((session, operation)) = identity {
            self.ledger
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .update_outbound(&session, operation, |saved| {
                    saved.session_retired = true;
                    Ok(())
                })
                .map_err(unavailable)?;
        }
        self.outbound = None;
        self.publish_outbound_recovery();
        if return_to_overview {
            self.controller.publish(|p| p.screen = ui::Screen::Overview);
        }
        Ok(())
    }
    async fn cleanup_outbound(&mut self) -> Result<()> {
        self.join_upload_source().await?;
        self.drain_upload_worker().await?;
        if let Some(owner) = &self.outbound {
            let (id, key) = (owner.id, owner.key.clone());
            // The original close may already have raced this query. No response
            // means retained uncertainty, never a fabricated Cancelled receipt.
            let _ = self.get_upload(id, key, true).await;
            self.finish_upload_session(id, false).await?;
        }
        // A failed local cleanup is durable debt, not a fabricated live task.
        self.cleanup_local_sources();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    fn key() -> ui::ShareKey {
        ui::ShareKey {
            export_id: "export1".into(),
            revision: 1,
            account_id: "a".repeat(64),
            device_id: "b".repeat(64),
            app_id: APP.into(),
            resource: centeral_sdk::protocol::ResourceKey {
                app_id: APP.into(),
                resource_id: "folder1".into(),
            },
            public_key: "c".repeat(64),
        }
    }
    fn view() -> ui::Projection {
        ui::Projection {
            scope: ui::Scope {
                controller: OpaqueId::new(),
                account_id: "a".repeat(64),
                generation: 7,
            },
            revision: 1,
            catalog: ui::CatalogState::Ready,
            own: Vec::new(),
            available: Vec::new(),
            addition_recovery: Vec::new(),
            pending_notifications: 0,
            choose_available: false,
            refresh_available: false,
            screen: ui::Screen::Browse(ui::Listing {
                id: OpaqueId::new(),
                share: key(),
                name: "Folder".into(),
                device_name: "Original device".into(),
                directory_handle: "child".into(),
                parent: Some(("Visible parent".into(), "root".into())),
                state: ui::CatalogState::Ready,
                entries: vec![wire::FolderEntry {
                    handle: "item1".into(),
                    name: "Report".into(),
                    directory: false,
                    size: Some(3),
                }],
                next_cursor: None,
                back_available: true,
                refresh_available: true,
                browse_available: true,
                save_copy_available: true,
                copy: None,
            }),
        }
    }
    pub(crate) fn controller(
        view: ui::Projection,
    ) -> (Arc<Controller>, mpsc::Receiver<ui::Intent>) {
        let (projection, _) = watch::channel(view.clone());
        let (commands, receiver) = mpsc::channel(8);
        let (stop_signal, _) = watch::channel(false);
        (
            Arc::new(Controller {
                scope: view.scope,
                projection,
                catalog_feedback: Mutex::new(CatalogFeedback::default()),
                cleanup_failure: Mutex::new(None),
                cancelled_access: Mutex::new(None),
                cancelled_review: Mutex::new(None),
                cancelled_upload: Mutex::new(None),
                commands,
                stopping: AtomicBool::new(false),
                publication_failed: AtomicBool::new(false),
                admission: Mutex::new(()),
                stop_signal,
                stops: Mutex::new(Stops::default()),
                close_jobs: Mutex::new(Vec::new()),
                actor: OnceLock::from(AsyncMutex::new(None)),
                closure: Mutex::new(None),
                registration_refresh: Mutex::new(None),
                #[cfg(test)]
                selected_paths: Mutex::new(None),
                #[cfg(test)]
                pending_inspection_selection: Mutex::new(None),
                #[cfg(test)]
                joined_receipts: Mutex::new(Vec::new()),
                #[cfg(test)]
                picker_trace: Mutex::new(PickerTrace::default()),
            }),
            receiver,
        )
    }
    pub(crate) fn controller_for_registration_refresh(
        view: ui::Projection,
        registration: AppRegistrationBinding,
    ) -> (Arc<Controller>, mpsc::Receiver<ui::Intent>) {
        let (owner, commands) = controller(view);
        owner.request_registration_refresh(registration).unwrap();
        (owner, commands)
    }
    #[test]
    fn admitted_copy_publishes_cancel_before_io_and_rejects_back() {
        let initial = view();
        let (owner, mut commands) = controller(initial.clone());
        let ui::Screen::Browse(listing) = initial.screen else {
            panic!("browser");
        };
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: 1,
                operation: ui::Operation::SaveCopy {
                    listing: listing.id,
                    share: listing.share.clone(),
                    item: listing.entries[0].clone(),
                },
            })
            .unwrap();
        assert!(commands.try_recv().is_ok());
        let admitted = owner.snapshot();
        let ui::Screen::Browse(current) = &admitted.screen else {
            panic!("browser");
        };
        assert!(!current.back_available);
        let copy = current.copy.as_ref().unwrap();
        owner.publish(|p| {
            if let ui::Screen::Browse(r) = &mut p.screen {
                r.copy.as_mut().unwrap().phase = ui::CopyPhase::Receiving {
                    bytes: 1,
                    total: Some(3),
                };
            }
        });
        assert!(copy.cancel_available);
        assert!(matches!(copy.phase, ui::CopyPhase::ChoosingDestination));
        assert!(!admissible(
            &admitted,
            &ui::Operation::LeaveBrowser {
                listing: current.id,
                share: current.share.clone()
            }
        ));
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: admitted.revision,
                operation: ui::Operation::CancelCopy {
                    listing: current.id,
                    share: current.share.clone(),
                    copy: copy.id,
                },
            })
            .unwrap();
        assert!(owner.stops.lock().unwrap().copy_cancelled);
        assert!(
            matches!(owner.snapshot().screen, ui::Screen::Browse(ref r) if !r.back_available && matches!(r.copy.as_ref().unwrap().phase, ui::CopyPhase::Cancelling))
        );
    }
    #[test]
    fn projection_exhaustion_rejects_dispatch_without_reusing_revision_or_claiming_cleanup() {
        let mut initial = view();
        initial.screen = ui::Screen::Overview;
        initial.refresh_available = true;
        initial.revision = u64::MAX;
        let (owner, mut commands) = controller(initial.clone());
        assert_eq!(
            owner.dispatch(ui::Intent {
                scope: initial.scope.clone(),
                projection_revision: initial.revision,
                operation: ui::Operation::Refresh,
            }),
            Err(ui::Issue::Unavailable)
        );
        assert!(commands.try_recv().is_err());
        assert_eq!(owner.snapshot(), initial);
        assert!(owner.stopping.load(Ordering::Acquire));
        assert!(*owner.stop_signal.borrow());
        let closure = owner.pending_closure();
        assert!(!closure.fully_closed() && !closure.can_release_current_owner());
        assert!(
            closure
                .errors
                .iter()
                .any(|error| error == PUBLICATION_FAILURE)
        );
    }

    #[test]
    fn feedback_exhaustion_retains_original_chooser_provenance_and_error() {
        let mut initial = view();
        initial.screen = ui::Screen::Overview;
        initial.catalog = ui::CatalogState::Failed(ui::Issue::Io);
        let (owner, mut commands) = controller(initial.clone());
        {
            let mut feedback = owner.catalog_feedback.lock().unwrap();
            feedback.generation = u64::MAX;
            feedback.chooser_previous = Some(ui::CatalogState::Failed(ui::Issue::PermissionLost));
        }
        owner.restore_choose_feedback();
        owner.cancel_choose(u64::MAX);
        owner.fail_choose(u64::MAX, ui::Issue::Changed);
        owner.fail(ui::Issue::Unavailable);
        assert_eq!(owner.snapshot(), initial);
        assert!(commands.try_recv().is_err());
        let feedback = owner.catalog_feedback.lock().unwrap();
        assert_eq!(feedback.generation, u64::MAX);
        assert_eq!(
            feedback.chooser_previous,
            Some(ui::CatalogState::Failed(ui::Issue::PermissionLost))
        );
        assert!(owner.stopping.load(Ordering::Acquire));
        assert!(!owner.pending_closure().can_release_current_owner());
    }

    #[tokio::test]
    async fn poisoned_cancellation_wakes_observation_and_retains_original_identity() {
        let mut initial = view();
        initial.screen = ui::Screen::Overview;
        initial.refresh_available = true;
        let (owner, mut commands) = controller(initial.clone());
        let editor = OpaqueId::new();
        let share = key();
        *owner.cancelled_access.lock().unwrap() = Some((editor, share.clone()));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = owner.cancelled_access.lock().unwrap();
            panic!("owned cancellation poison fixture");
        }));
        assert!(poisoned.is_err());

        let observation = owner.observe(initial.revision);
        tokio::pin!(observation);
        assert!(futures::poll!(observation.as_mut()).is_pending());
        assert_eq!(
            owner.dispatch(ui::Intent {
                scope: initial.scope.clone(),
                projection_revision: initial.revision,
                operation: ui::Operation::Refresh,
            }),
            Err(ui::Issue::Unavailable)
        );
        assert!(commands.try_recv().is_err());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), observation)
                .await
                .expect("publication failure must wake the original observer"),
            initial
        );
        owner.settle_access_cancellation(editor, &share);
        assert_eq!(
            *owner
                .cancelled_access
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            Some((editor, share))
        );
        let closure = owner.pending_closure();
        assert!(closure.actor_running && closure.cleanup_pending);
        assert!(!closure.tasks_joined && !closure.local_io_joined && !closure.sessions_settled);
        assert!(
            closure
                .errors
                .iter()
                .any(|error| error == PUBLICATION_FAILURE)
        );
    }

    #[test]
    fn stale_intent_clears_pending_with_new_observation_without_admission() {
        let initial = view();
        let (owner, mut commands) = controller(initial);
        let revision = owner.snapshot().revision;
        let mut scope = owner.scope();
        scope.generation += 1;
        assert_eq!(
            owner.dispatch(ui::Intent {
                scope,
                projection_revision: revision,
                operation: ui::Operation::Refresh
            }),
            Err(ui::Issue::Changed)
        );
        assert!(commands.try_recv().is_err());
        assert!(owner.snapshot().revision > revision);

        let mut initial = view();
        initial.screen = ui::Screen::Overview;
        let (owner, mut commands) = controller(initial);
        let before_cancel = owner.snapshot();
        owner.cancel_choose(owner.choose_generation());
        let after_cancel = owner.snapshot();
        assert_eq!(after_cancel.catalog, before_cancel.catalog);
        assert_eq!(after_cancel.own, before_cancel.own);
        assert_eq!(after_cancel.available, before_cancel.available);
        assert!(after_cancel.revision > before_cancel.revision);
        assert!(commands.try_recv().is_err());
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        owner.publish(|p| p.choose_available = true);
        owner.cancel_choose(owner.choose_generation());
        assert_eq!(owner.snapshot().catalog, ui::CatalogState::Ready);

        // A genuine error with the same value is a new owner of the feedback.
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        let cancelled_generation = owner.choose_generation();
        owner.fail(ui::Issue::Io);
        owner.cancel_choose(cancelled_generation);
        owner.restore_choose_feedback();
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::Io)
        );

        // Explicit Cancel preserves an earlier genuine failure, never inventing Ready.
        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Failed(ui::Issue::PermissionLost));
        owner.cancel_choose(owner.choose_generation());
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::PermissionLost)
        );
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        owner.cancel_choose(owner.choose_generation());
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::PermissionLost)
        );
        // Successful Choose keeps the same provenance behavior.
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        owner.restore_choose_feedback();
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::PermissionLost)
        );

        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Ready);
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        let pending_generation = owner.choose_generation();
        let mut wrong_scope = owner.scope();
        wrong_scope.generation += 1;
        assert_eq!(
            owner.dispatch(ui::Intent {
                scope: wrong_scope,
                projection_revision: owner.snapshot().revision,
                operation: ui::Operation::ChooseFolder,
            }),
            Err(ui::Issue::Changed)
        );
        assert!(commands.try_recv().is_err());
        owner.fail_choose(pending_generation, ui::Issue::Io);
        owner.cancel_choose(pending_generation);
        owner.restore_choose_feedback();
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::Changed)
        );

        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Ready);
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        let cancelled_generation = owner.choose_generation();
        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Loading);
        owner.cancel_choose(cancelled_generation);
        assert_eq!(owner.snapshot().catalog, ui::CatalogState::Loading);
        owner.cancel_choose(owner.choose_generation());
        owner.restore_choose_feedback();
        assert_eq!(owner.snapshot().catalog, ui::CatalogState::Loading);

        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Ready);
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        owner.publish(|p| {
            p.screen = ui::Screen::Review(ui::Review {
                id: OpaqueId::new(),
                key: key(),
                name: "Folder".into(),
                local_path: "selected folder".into(),
                recipients: ui::AccessSummary::Checking,
                purpose: ui::ReviewPurpose::StartSharing,
                access: None,
                additions: None,
                phase: ui::ExportPhase::Opening,
                start_available: false,
                cancel_available: true,
            })
        });
        let before_cancel = owner.snapshot();
        owner.cancel_choose(owner.choose_generation());
        assert_eq!(owner.snapshot().screen, before_cancel.screen);
        assert_eq!(owner.snapshot().catalog, before_cancel.catalog);
        owner.fail(ui::Issue::PermissionLost);
        assert_eq!(owner.snapshot().catalog, ui::CatalogState::Ready);
        assert!(matches!(owner.snapshot().screen, ui::Screen::Review(ref r)
            if r.phase == ui::ExportPhase::Failed(ui::Issue::PermissionLost)));
        owner.publish(|p| p.screen = ui::Screen::Overview);
        owner.restore_choose_feedback();
        assert_eq!(owner.snapshot().catalog, ui::CatalogState::Ready);

        owner.publish_catalog(|p| p.catalog = ui::CatalogState::Ready);
        owner.fail_choose(owner.choose_generation(), ui::Issue::Io);
        let cancelled_generation = owner.choose_generation();
        owner.request_stop();
        owner.cancel_choose(cancelled_generation);
        owner.cancel_choose(owner.choose_generation());
        owner.restore_choose_feedback();
        assert_eq!(
            owner.snapshot().catalog,
            ui::CatalogState::Failed(ui::Issue::Io)
        );
        assert!(!owner.snapshot().choose_available);
    }
    #[test]
    fn parent_admission_uses_retained_handle_not_display_label() {
        let capped = vec![("Parent label".to_owned(), "parent-handle".to_owned()); MAX_BREADCRUMBS];
        assert!(navigation_within_bound(&capped, "current", "parent-handle"));
        assert!(navigation_within_bound(&capped, "current", "current"));
        assert!(!navigation_within_bound(&capped, "current", "deeper"));
        let projection = view();
        let ui::Screen::Browse(r) = &projection.screen else {
            panic!("browser");
        };
        assert!(admissible(
            &projection,
            &ui::Operation::List {
                listing: r.id,
                share: r.share.clone(),
                directory: "root".into(),
                cursor: None
            }
        ));
        assert!(!admissible(
            &projection,
            &ui::Operation::List {
                listing: r.id,
                share: r.share.clone(),
                directory: "Visible parent".into(),
                cursor: None
            }
        ));
        let mut changed = r.entries[0].clone();
        changed.handle = "different".into();
        assert!(!admissible(
            &projection,
            &ui::Operation::SaveCopy {
                listing: r.id,
                share: r.share.clone(),
                item: changed
            }
        ));
    }
    #[tokio::test]
    async fn repeated_stop_wakes_observer_and_never_claims_actor_join() {
        let (owner, _commands) = controller(view());
        let before = owner.snapshot().revision;
        owner.request_stop();
        let first = owner.observe(before).await;
        assert!(first.revision > before);
        owner.request_stop();
        let second = owner.observe(first.revision).await;
        assert!(second.revision > first.revision);
        assert!(!owner.join().await.fully_closed());
    }
    #[test]
    fn original_journal_prefix_survives_reopen_and_excludes_second_owner() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("requester");
        let account = "a".repeat(64);
        let mut first = Ledger::open(&directory, &account).unwrap();
        let operation = first.begin().unwrap();
        assert!(first.begin().is_err());
        assert!(Ledger::open(&directory, &account).is_err());
        drop(first);
        let mut reopened = Ledger::open(&directory, &account).unwrap();
        assert_eq!(reopened.pending(), Some(operation.clone()));
        assert!(reopened.begin().is_err());
        reopened.retired().unwrap();
        let next = reopened.begin().unwrap();
        assert_eq!(next.namespace, operation.namespace);
        assert_eq!(next.sequence, operation.sequence + 1);
    }
    #[test]
    fn journal_lock_symlink_does_not_write_another_file() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("requester");
        std::fs::create_dir(&directory).unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, directory.join("owner.lock")).unwrap();
        assert!(Ledger::open(&directory, &"a".repeat(64)).is_err());
        assert_eq!(std::fs::read(outside).unwrap(), b"untouched");
    }
    #[test]
    fn closure_requires_every_original_owner_and_not_a_close_acceptance() {
        assert_registration_refresh_fences();
        assert_actual_review_audience_and_stopped_owner_restart();
        assert_outbound_admission_and_receipt_retirement();
        let mut closure = Closure {
            actor_running: false,
            tasks_joined: true,
            local_io_joined: true,
            sessions_settled: true,
            cleanup_pending: false,
            retained_recovery: None,
            deferred_notifications: Vec::new(),
            acknowledged_review_failures: Vec::new(),
            errors: Vec::new(),
        };
        assert!(closure.fully_closed());
        closure.cleanup_pending = true;
        assert!(!closure.fully_closed());
        assert!(!closure.can_release_current_owner());
        closure.retained_recovery = Some(PathBuf::from("/retained/original/operations.json"));
        assert!(closure.can_release_current_owner());
        assert!(
            !closure.fully_closed(),
            "historical recovery is not declared retired"
        );
        closure.local_io_joined = false;
        assert!(
            !closure.can_release_current_owner(),
            "durable debt never excuses live IO"
        );
        closure.local_io_joined = true;
        closure.tasks_joined = false;
        assert!(
            !closure.can_release_current_owner(),
            "an unjoined/panicked owner remains held"
        );
        closure.tasks_joined = true;
        closure.retained_recovery = None;
        closure.cleanup_pending = false;
        closure.local_io_joined = false;
        assert!(!closure.fully_closed());
        closure.local_io_joined = true;
        closure.sessions_settled = false;
        assert!(!closure.fully_closed());
    }
    #[test]
    fn failed_review_acknowledgement_requires_presented_exact_admitted_cancel() {
        for phase in [
            ui::ExportPhase::Failed(ui::Issue::Unavailable),
            ui::ExportPhase::Ready,
        ] {
            let id = OpaqueId::new();
            let share = key();
            let mut initial = view();
            initial.screen = ui::Screen::Review(ui::Review {
                id,
                key: share.clone(),
                name: "Owned review".into(),
                local_path: "/owned/missing".into(),
                recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
                purpose: ui::ReviewPurpose::StartSharing,
                access: None,
                additions: None,
                phase: phase.clone(),
                start_available: false,
                cancel_available: true,
            });
            let (owner, mut commands) = controller(initial.clone());
            let intent = ui::Intent {
                scope: owner.scope(),
                projection_revision: initial.revision,
                operation: ui::Operation::CancelReview {
                    review: id,
                    share: share.clone(),
                },
            };
            owner.dispatch(intent.clone()).unwrap();
            assert_eq!(commands.try_recv().unwrap().operation, intent.operation);
            let admitted = owner.cancelled_review.lock().unwrap().clone().unwrap();
            assert_eq!(
                admitted.failure_presented,
                matches!(phase, ui::ExportPhase::Failed(_))
            );
            assert!(admitted.matches_review(&owner.snapshot()));
            assert!(matches!(owner.snapshot().screen, ui::Screen::Review(shown)
                if shown.phase == ui::ExportPhase::Stopping));
            let mut replaced = owner.snapshot();
            let ui::Screen::Review(shown) = &mut replaced.screen else {
                unreachable!()
            };
            shown.id = OpaqueId::new();
            assert!(
                !admitted.matches_review(&replaced),
                "same-share replacement review inherited acknowledgement"
            );

            let (rejected, receiver) = controller(initial);
            drop(receiver);
            let intent = ui::Intent {
                scope: rejected.scope(),
                projection_revision: rejected.snapshot().revision,
                operation: ui::Operation::CancelReview { review: id, share },
            };
            assert_eq!(rejected.dispatch(intent), Err(ui::Issue::Unavailable));
            assert!(
                rejected.cancelled_review.lock().unwrap().is_none(),
                "failed queue admission created an acknowledged cancellation"
            );
        }
    }
    fn assert_registration_refresh_fences() {
        let mut original = copy_identity().context.registration;
        original.app.protocols.push(upload::PROTOCOL.into());
        let mut current = original.clone();
        current.registration_revision = "registration2".into();
        assert_eq!(
            registration_refresh_candidate(Some(&original), Some(&current)),
            Some(current.clone())
        );
        assert!(registration_refresh_candidate(Some(&original), Some(&original)).is_none());
        assert!(registration_refresh_candidate(None, Some(&current)).is_none());
        assert!(registration_refresh_candidate(Some(&original), None).is_none());
        for change in 0..6 {
            let mut rejected = current.clone();
            match change {
                0 => rejected.account_public_key = "d".repeat(64),
                1 => rejected.provider_instance = "e".repeat(32),
                2 => rejected.app.display_name.push_str(" changed"),
                3 => rejected.registration_revision.clear(),
                4 => rejected.app.protocols.push("different-protocol".into()),
                _ => rejected.app.protocols.reverse(),
            }
            assert!(registration_refresh_candidate(Some(&original), Some(&rejected)).is_none());
        }
        let mut initial = view();
        initial.screen = ui::Screen::Overview;
        initial.refresh_available = true;
        initial.choose_available = true;
        let (owner, mut commands) = controller(initial.clone());
        owner.select_owned_outcomes(vec![(true, Ok(None))]);
        assert_eq!(owner.owned_picker_outcomes_remaining(), 1);
        let stale = ui::Intent {
            scope: owner.scope(),
            projection_revision: initial.revision,
            operation: ui::Operation::ChooseFolder,
        };
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: initial.revision,
                operation: ui::Operation::Refresh,
            })
            .unwrap();
        assert_eq!(
            owner.request_registration_refresh(current.clone()),
            Err(ui::Issue::Unavailable),
            "an admitted queued command cannot be discarded for a successor"
        );
        assert!(matches!(
            commands.try_recv().unwrap().operation,
            ui::Operation::Refresh
        ));
        owner.request_registration_refresh(current.clone()).unwrap();
        assert_eq!(owner.take_registration_refresh(), Some(current.clone()));
        assert!(
            owner.take_registration_refresh().is_none(),
            "only one bridge consumes the ticket"
        );
        assert_eq!(owner.dispatch(stale), Err(ui::Issue::Changed));
        assert!(
            commands.try_recv().is_err(),
            "old actor admits no new operation after handoff"
        );
        assert_eq!(
            owner.request_registration_refresh(current.clone()),
            Err(ui::Issue::Cancelled)
        );
        let (blocked, _blocked_commands) = controller(initial.clone());
        blocked.stops.lock().unwrap().upload_close_started = true;
        assert_eq!(
            blocked.request_registration_refresh(current.clone()),
            Err(ui::Issue::Unavailable),
            "original Close ownership cannot be discarded"
        );
        let (cancelled, _cancelled_commands) =
            controller_for_registration_refresh(initial, current);
        cancelled.request_stop();
        assert!(
            cancelled.take_registration_refresh().is_none(),
            "ordinary retirement cancels recovery"
        );
        let root = tempfile::tempdir().unwrap();
        let mut ledger =
            Ledger::open(&root.path().join("requester"), &original.account_public_key).unwrap();
        assert!(ledger.idle_for_registration_refresh());
        ledger.begin().unwrap();
        assert!(
            !ledger.idle_for_registration_refresh(),
            "uncertain original session cannot transfer"
        );
        ledger.retired().unwrap();
        assert!(ledger.idle_for_registration_refresh());
    }
    fn assert_outbound_admission_and_receipt_retirement() {
        let key = key();
        let id = OpaqueId::new();
        let confirmation = OpaqueId::new();
        let mut initial = view();
        initial.screen = ui::Screen::AddFile(ui::AddFile {
            id,
            key: key.clone(),
            name: "Folder".into(),
            device_name: "Original device".into(),
            directory: Some(wire::ROOT_HANDLE.into()),
            source: Some(ui::AddFileSource {
                name: "new.txt".into(),
                display_path: "/owned/new.txt".into(),
                size: 3,
                sha256: "a".repeat(64),
            }),
            confirmation: Some(confirmation),
            max_file_bytes: upload::MAX_FILE_BYTES,
            phase: ui::AddFilePhase::Ready,
            choose_available: false,
            add_available: true,
            get_available: false,
            cancel_available: true,
            close_available: false,
            cleanup_pending: false,
        });
        // The library fixture includes this controller without the UI reducer.
        // Exercise the same exact recovery intent produced by Check result.
        let mut recovery = initial.clone();
        if let ui::Screen::AddFile(row) = &mut recovery.screen {
            row.phase = ui::AddFilePhase::RecoveryRequired;
            row.add_available = false;
            row.get_available = true;
            row.confirmation = None;
            row.cleanup_pending = true;
        }
        let get = ui::Operation::GetUpload {
            upload: id,
            share: key.clone(),
        };
        assert!(!admissible(
            &recovery,
            &ui::Operation::GetUpload {
                upload: OpaqueId::new(),
                share: key.clone()
            }
        ));
        let mut foreign = key.clone();
        foreign.revision += 1;
        assert!(!admissible(
            &recovery,
            &ui::Operation::GetUpload {
                upload: id,
                share: foreign
            }
        ));
        let (checking, mut recovery_commands) = controller(recovery.clone());
        checking
            .dispatch(ui::Intent {
                scope: checking.scope(),
                projection_revision: recovery.revision,
                operation: get.clone(),
            })
            .unwrap();
        assert_eq!(
            recovery_commands.try_recv().unwrap(),
            ui::Intent {
                scope: recovery.scope.clone(),
                projection_revision: recovery.revision,
                operation: get.clone(),
            }
        );
        let verifying = checking.snapshot();
        let ui::Screen::AddFile(row) = &verifying.screen else {
            panic!("original recovery");
        };
        assert_eq!((row.id, &row.key), (id, &key));
        assert!(matches!(row.phase, ui::AddFilePhase::Verifying) && row.cleanup_pending);
        assert!(
            !row.choose_available
                && !row.add_available
                && !row.get_available
                && !row.close_available
        );
        assert_eq!(
            checking.dispatch(ui::Intent {
                scope: checking.scope(),
                projection_revision: verifying.revision,
                operation: get
            }),
            Err(ui::Issue::Changed)
        );
        assert!(matches!(
            recovery_commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let (owner, mut commands) = controller(initial.clone());
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: initial.revision,
                operation: ui::Operation::AddFile {
                    upload: id,
                    share: key.clone(),
                    confirmation,
                },
            })
            .unwrap();
        assert!(matches!(
            commands.try_recv().unwrap().operation,
            ui::Operation::AddFile { .. }
        ));
        let admitted = owner.snapshot();
        assert!(admissible(
            &admitted,
            &ui::Operation::CancelUpload {
                upload: id,
                share: key.clone()
            }
        ));
        assert!(!admissible(
            &admitted,
            &ui::Operation::AddFile {
                upload: id,
                share: key.clone(),
                confirmation
            }
        ));
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: admitted.revision,
                operation: ui::Operation::CancelUpload {
                    upload: id,
                    share: key.clone(),
                },
            })
            .unwrap();
        assert!(matches!(
            commands.try_recv().unwrap().operation,
            ui::Operation::CancelUpload { .. }
        ));
        // A real completion publication with all actions re-enabled must still
        // respect the already admitted original cancellation.
        owner.publish(|p| {
            if let ui::Screen::AddFile(r) = &mut p.screen {
                r.phase = ui::AddFilePhase::Ready;
                r.choose_available = true;
                r.add_available = true;
                r.get_available = true;
                r.cancel_available = true;
                r.close_available = true;
            }
        });
        let ui::Screen::AddFile(cancelled) = owner.snapshot().screen else {
            panic!("original upload");
        };
        assert!(
            !cancelled.choose_available
                && !cancelled.add_available
                && !cancelled.get_available
                && !cancelled.cancel_available
                && !cancelled.close_available
        );
        assert!(
            owner
                .start_upload_work::<()>(id, &key, |_| panic!("Cancel won before worker admission"))
                .unwrap()
                .is_none()
        );
        // The same final gate used after write-ahead persistence owns both
        // actual worker creation and its independently reachable stop handle.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let source_root = tempfile::tempdir().unwrap();
            let source_path = source_root.path().join("captured.txt");
            std::fs::write(&source_path, b"captured bytes").unwrap();
            let (handoff, _commands) = controller(initial.clone());
            let mut source_ledger =
                Ledger::open(&source_root.path().join("source-ledger"), &"a".repeat(64)).unwrap();
            let stage = uploader::SourceStage::from_anonymous(
                source_ledger
                    .prepare_source_stage(
                        &key,
                        upload::UploadProfile::LegacyV1,
                        upload::MAX_FILE_BYTES,
                    )
                    .unwrap(),
            )
            .unwrap();
            let mut worker = handoff
                .start_upload_work(id, &key, |stops| {
                    assert!(
                        handoff.admission.try_lock().is_err(),
                        "spawn and stop publication share admission"
                    );
                    let worker = uploader::SourceWorker::start(
                        source_path,
                        stage,
                        upload::UploadProfile::LegacyV1,
                        upload::MAX_FILE_BYTES,
                    );
                    stops.upload = Some(worker.stop_handle());
                    Ok(worker)
                })
                .unwrap()
                .unwrap();
            let stop = handoff.stops.lock().unwrap().upload.clone().unwrap();
            handoff.request_stop();
            assert!(
                stop.requested(),
                "Stop reaches the worker whose admission won"
            );
            assert!(
                handoff
                    .start_upload_work::<()>(id, &key, |_| panic!("stopped owner spawned work"))
                    .unwrap()
                    .is_none()
            );
            assert!(worker.join(Duration::from_secs(5)).await.unwrap().is_some());
            handoff
                .close_jobs
                .lock()
                .unwrap()
                .push(tokio::spawn(async { Ok(()) }));
            let jobs = handoff.retire_upload_close_registration().unwrap();
            assert_eq!(jobs.len(), 1);
            handoff.request_stop();
            assert!(
                handoff.close_jobs.lock().unwrap().is_empty(),
                "retired registration cannot create a late Close job"
            );
            assert!(handoff.stops.lock().unwrap().upload.is_none());
            for job in jobs {
                job.await.unwrap().unwrap();
            }
        });
        owner.publish(|p| {
            p.screen = ui::Screen::Overview;
            p.available = vec![ui::AvailableShare {
                key: key.clone(),
                name: "Folder".into(),
                device_name: "Device".into(),
                issue: None,
                browse_available: true,
            }];
            p.addition_recovery = vec![ui::AdditionRecovery {
                key: key.clone(),
                name: "new.txt".into(),
                size: 3,
                committed: false,
                local_source_cleanup: false,
            }];
        });
        let retained = owner.snapshot();
        assert!(!admissible(
            &retained,
            &ui::Operation::CheckAdditions(key.clone())
        ));
        assert!(
            admissible(&retained, &ui::Operation::Browse(key.clone())),
            "cold additions debt does not prohibit reading"
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requester");
        let account = "a".repeat(64);
        let mut ledger = Ledger::open(&path, &account).unwrap();
        // Successful capture detaches an empty private file before source IO;
        // cancel and process loss cannot leave captured user bytes named here.
        let stage_path = directory.path().join("source-stages");
        let mut stage_ledger = Ledger::open(&stage_path, &account).unwrap();
        let mut anonymous = stage_ledger
            .prepare_source_stage(
                &key,
                upload::UploadProfile::streaming(),
                upload::MAX_RECEIVING_BYTES,
            )
            .unwrap();
        assert_eq!(
            std::os::unix::fs::MetadataExt::nlink(&anonymous.metadata().unwrap()),
            0
        );
        assert!(stage_ledger.state.local_source_stages.is_empty());
        anonymous
            .write_all(b"captured only after durable unlink")
            .unwrap();
        assert!(stage_ledger.directory.entries().unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("source-stage-")
        }));
        drop(anonymous);
        // Crash window: a persisted creation intent cannot identify an existing
        // file whose identity was never recorded. Refresh must not erase it.
        let debt = LocalSourceStage {
            id: "e".repeat(32),
            resource: key.resource.clone(),
            public_key: key.public_key.clone(),
            host_account: key.account_id.clone(),
            host_device: key.device_id.clone(),
            export_id: key.export_id.clone(),
            export_revision: key.revision,
            profile: upload::UploadProfile::LegacyV1,
            reserved_bytes: upload::MAX_FILE_BYTES,
            identity: None,
        };
        stage_ledger.state.local_source_stages.push(debt.clone());
        stage_ledger.save().unwrap();
        std::fs::write(stage_path.join(debt.filename()), b"").unwrap();
        drop(stage_ledger);
        let mut stage_ledger = Ledger::open(&stage_path, &account).unwrap();
        stage_ledger.cleanup_source_stages();
        assert!(stage_path.join(debt.filename()).exists());
        assert_eq!(stage_ledger.state.local_source_stages.len(), 1);
        assert!(
            !stage_ledger.state.pending && stage_ledger.state.outbound_uploads.is_empty(),
            "local creation debt cannot dispatch or reconstruct a remote operation"
        );
        assert!(!stage_ledger.idle_for_registration_refresh());
        // The test owns this empty file; model a durable identity captured before
        // a crash, then prove reopening cleans only that exact empty stage.
        let identity = std::fs::metadata(stage_path.join(debt.filename())).unwrap();
        stage_ledger.state.local_source_stages[0].identity = Some((
            std::os::unix::fs::MetadataExt::dev(&identity),
            std::os::unix::fs::MetadataExt::ino(&identity),
        ));
        stage_ledger.save().unwrap();
        drop(stage_ledger);
        let mut stage_ledger = Ledger::open(&stage_path, &account).unwrap();
        stage_ledger.cleanup_source_stages();
        assert!(!stage_path.join(debt.filename()).exists());
        assert!(stage_ledger.state.local_source_stages.is_empty());
        assert!(stage_ledger.idle_for_registration_refresh());
        // An acknowledged unlink followed by interrupted directory/journal sync
        // retains an absent-path intent. Cleanup syncs again before retiring it.
        stage_ledger.state.local_source_stages.push(debt.clone());
        stage_ledger.save().unwrap();
        drop(stage_ledger);
        let mut stage_ledger = Ledger::open(&stage_path, &account).unwrap();
        stage_ledger.cleanup_source_stages();
        assert!(stage_ledger.state.local_source_stages.is_empty());
        // Even the expected inode is not removable once it contains bytes.
        std::fs::write(stage_path.join(debt.filename()), b"keep this data").unwrap();
        let metadata = std::fs::metadata(stage_path.join(debt.filename())).unwrap();
        let mut changed = debt.clone();
        changed.identity = Some((
            std::os::unix::fs::MetadataExt::dev(&metadata),
            std::os::unix::fs::MetadataExt::ino(&metadata),
        ));
        stage_ledger.state.local_source_stages.push(changed);
        stage_ledger.save().unwrap();
        stage_ledger.cleanup_source_stages();
        assert_eq!(
            std::fs::read(stage_path.join(debt.filename())).unwrap(),
            b"keep this data"
        );
        assert_eq!(stage_ledger.state.local_source_stages.len(), 1);
        assert!(
            stage_ledger
                .prepare_source_stage(
                    &key,
                    upload::UploadProfile::LegacyV1,
                    upload::MAX_FILE_BYTES
                )
                .is_err(),
            "original export retains exact local debt"
        );
        drop(stage_ledger);
        let operation = ledger.begin().unwrap();
        let mut original = copy_identity().context;
        original.session.protocol = upload::PROTOCOL.into();
        original
            .registration
            .app
            .protocols
            .push(upload::PROTOCOL.into());
        original.session.metadata = BTreeMap::from([
            (
                "centeral.live_folder.export_id".into(),
                original.export_id.clone(),
            ),
            (
                "centeral.live_folder.export_revision".into(),
                original.export_revision.to_string(),
            ),
        ]);
        let intent = upload::Intent {
            parent: wire::ROOT_HANDLE.into(),
            name: "new.txt".into(),
            size: 3,
            sha256: "a".repeat(64),
        };
        let record = OutboundJournal {
            profile: upload::UploadProfile::LegacyV1,
            registration: original.registration,
            session_operation: operation,
            session: original.session,
            peer: original.peer,
            export_id: original.export_id,
            export_revision: original.export_revision,
            resource: key.resource,
            public_key: key.public_key,
            operation: 7,
            intent: intent.clone(),
            receipt: None,
            not_admitted: false,
            forgotten: false,
            session_retired: false,
        };
        ledger.retain_outbound(record).unwrap();
        assert!(ledger.state.host_upload.is_none() && ledger.state.destination.is_none());
        assert!(
            ledger
                .update_outbound("session1", 7, |saved| {
                    saved.forgotten = true;
                    Ok(())
                })
                .is_err(),
            "no acknowledgement without an exact durable terminal receipt"
        );
        let receipt = upload::Receipt {
            operation: 7,
            intent: intent.clone(),
            bytes: 3,
            sha256: intent.sha256.clone(),
            phase: upload::Phase::Committed,
        };
        let mut foreign = receipt.clone();
        foreign.intent.name = "other.txt".into();
        assert!(
            ledger
                .retain_outbound_receipt("session1", &foreign)
                .is_err()
        );
        ledger
            .retain_outbound_receipt("session1", &receipt)
            .unwrap();
        drop(ledger);
        let mut ledger = Ledger::open(&path, &account).unwrap();
        let persisted = ledger.outbound_for("session1", 7).unwrap();
        assert_eq!(persisted.receipt.as_ref(), Some(&receipt));
        assert!(!persisted.settled());
        ledger
            .update_outbound("session1", 7, |saved| {
                saved.forgotten = true;
                Ok(())
            })
            .unwrap();
        assert!(
            !ledger.outbound_for("session1", 7).unwrap().settled(),
            "Forget is not local session retirement"
        );
        ledger.retired().unwrap();
        assert!(
            !ledger.idle_for_registration_refresh(),
            "unsettled original session blocks recovery even with no pending operation"
        );
        ledger
            .update_outbound("session1", 7, |saved| {
                saved.session_retired = true;
                Ok(())
            })
            .unwrap();
        assert!(ledger.outbound_for("session1", 7).unwrap().settled());
        assert_eq!(
            ledger.state.outbound_uploads.len(),
            1,
            "settled history is still retained"
        );
        let durable = std::fs::read(path.join("operations.json")).unwrap();
        assert!(
            ledger.idle_for_registration_refresh(),
            "validated settled history is not live recovery debt"
        );
        drop(ledger);
        let reopened = Ledger::open(&path, &account).unwrap();
        assert!(reopened.idle_for_registration_refresh());
        assert_eq!(reopened.state.outbound_uploads.len(), 1);
        assert_eq!(
            reopened
                .outbound_for("session1", 7)
                .unwrap()
                .receipt
                .as_ref(),
            Some(&receipt)
        );
        assert_eq!(
            std::fs::read(path.join("operations.json")).unwrap(),
            durable,
            "checking and reacquiring idle eligibility must not prune or rewrite history"
        );
    }
    fn copy_identity() -> copy::CopyIdentity {
        use centeral_sdk::protocol::{AppRecord, SessionPeerRecord, SessionRecord};
        copy::CopyIdentity {
            context: RequestContext {
                registration: AppRegistrationBinding {
                    account_public_key: "a".repeat(64),
                    provider_instance: "b".repeat(32),
                    app: AppRecord {
                        id: APP.into(),
                        display_name: "Shared folders".into(),
                        protocols: vec![wire::PROTOCOL.into()],
                    },
                    registration_revision: "registration1".into(),
                },
                session: SessionRecord {
                    id: "session1".into(),
                    owner_app: APP.into(),
                    target: Target::device("c".repeat(64)),
                    protocol: wire::PROTOCOL.into(),
                    transport: SessionTransport::ReliableStream,
                    status: SessionStatus::Open,
                    metadata: BTreeMap::new(),
                    created_at: 1,
                },
                peer: SessionPeerRecord {
                    session_id: "session1".into(),
                    account_public_key: "a".repeat(64),
                    device_id: "c".repeat(64),
                    initiated_by_local: true,
                },
                export_id: "export1".into(),
                export_revision: 1,
            },
            descriptor: centeral_sdk::live_folder_request::CopyDescriptor {
                token: "copy1".into(),
                item: "item1".into(),
                version: "stamp1".into(),
                size: 3,
            },
            operation: fresh_id(),
        }
    }
    #[tokio::test]
    async fn joined_destination_receipt_is_the_only_commit_projection_input() {
        use centeral_sdk::{file_transfer::TransferDigest, live_folder_request::CopyComplete};
        let root = tempfile::tempdir().unwrap();
        let identity = copy_identity();
        let proof = RootProof::open_existing(root.path()).unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let storage =
            copy::CopyDestination::create(dir, proof, identity.clone(), "saved.txt".into())
                .unwrap();
        let mut worker = copy::CopyWorker::start(storage);
        worker
            .write_chunk(&identity, 0, b"abc".to_vec())
            .await
            .unwrap();
        let mut digest = TransferDigest::default();
        digest.update(b"abc").unwrap();
        worker
            .complete(
                &identity,
                CopyComplete {
                    token: identity.descriptor.token.clone(),
                    version: identity.descriptor.version.clone(),
                    size: 3,
                    sha256: digest.sha256(),
                    eof: true,
                },
            )
            .await
            .unwrap();
        let mut outcome = worker
            .join(Duration::from_secs(5))
            .await
            .unwrap()
            .expect("original worker joined");
        let receipt = outcome.result.as_ref().unwrap();
        assert!(!receipt.remote_cleanup_observed);
        assert!(matches!(
            committed(receipt, &root.path().join("saved.txt")),
            ui::CopyPhase::Committed { bytes: 3, .. }
        ));
        outcome.destination.cleanup_owned_partial().unwrap();
        assert_eq!(
            std::fs::read(root.path().join("saved.txt")).unwrap(),
            b"abc"
        );
    }
    #[test]
    fn destination_intent_is_retained_before_io_and_not_cleared_by_session_retirement() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("requester");
        let mut ledger = Ledger::open(&directory, &"a".repeat(64)).unwrap();
        ledger.begin().unwrap();
        ledger
            .retain_destination(DestinationIntent {
                identity: copy_identity(),
                destination: root.path().join("saved.txt"),
            })
            .unwrap();
        ledger.retired().unwrap();
        drop(ledger);
        let mut reopened = Ledger::open(&directory, &"a".repeat(64)).unwrap();
        assert!(reopened.pending().is_none());
        assert!(reopened.state.destination.is_some());
        reopened.destination_resolved().unwrap();
        drop(reopened);
        assert!(
            Ledger::open(&directory, &"a".repeat(64))
                .unwrap()
                .state
                .destination
                .is_none()
        );
    }
    fn assert_actual_review_audience_and_stopped_owner_restart() {
        use centeral::service::{
            LinuxFolderAudienceAccount, LinuxFolderAudienceDevice, LinuxFolderContext,
        };
        use centeral_sdk::live_folder_policy::{
            FolderEffectiveRights, FolderGrant, FolderPolicy, FolderPolicyMode, FolderPolicyScope,
            FolderPolicyState, FolderPolicyTarget, FolderPrincipal, FolderRights,
        };
        use centeral_sdk::protocol::{GroupMember, GroupRecord, GroupRole};
        let key = key();
        let context = LinuxFolderContext {
            export_id: key.export_id.clone(),
            revision: key.revision,
            account: key.account_id.clone(),
            device: key.device_id.clone(),
            app: APP.into(),
            resource: key.resource.clone(),
            public_key: key.public_key.clone(),
        };
        let allowed = FolderRights {
            read: true,
            write: false,
        };
        let group_rights = FolderRights {
            read: true,
            write: true,
        };
        let owner_grant = FolderGrant {
            principal: FolderPrincipal::Account {
                account: context.account.clone(),
            },
            rights: allowed,
        };
        let mut policy = FolderPolicyState {
            scope: FolderPolicyScope {
                target: FolderPolicyTarget {
                    provider_instance: "fixture-provider".into(),
                    export_id: context.export_id.clone(),
                    export_revision: context.revision,
                },
                account: context.account.clone(),
                device: context.device.clone(),
                resource: context.resource.clone(),
                public_key: context.public_key.clone(),
                root_binding: "f".repeat(64),
            },
            revision: 3,
            mode: FolderPolicyMode::Explicit,
            policy: Some(FolderPolicy {
                version: 1,
                ceiling: allowed,
                grants: vec![owner_grant.clone()],
            }),
            write_supported: false,
            accounts: vec![],
            groups: vec![],
            audience: vec![
                FolderEffectiveRights {
                    account: context.account.clone(),
                    resource_rights: group_rights,
                    sources: vec![owner_grant],
                    requested: allowed,
                    effective: allowed,
                },
                // Resource membership does not override this folder's narrower policy.
                FolderEffectiveRights {
                    account: "e".repeat(64),
                    resource_rights: group_rights,
                    sources: vec![],
                    requested: FolderRights::default(),
                    effective: FolderRights::default(),
                },
            ],
        };
        let mut audience = LinuxFolderAudience {
            account: context.account.clone(),
            resource: context.resource.clone(),
            public_key: context.public_key.clone(),
            linked_devices: vec![LinuxFolderAudienceDevice {
                id: "d".repeat(64),
                name: "Laptop\nName".into(),
            }],
            groups: vec![GroupRecord {
                id: "group1".into(),
                name: "Readers".into(),
                members: vec![GroupMember {
                    public_key: "e".repeat(64),
                    role: GroupRole::Member,
                }],
                resources: vec![context.resource.clone()],
                created_at: 1,
            }],
            connected_accounts: vec!["e".repeat(64)],
            accounts: vec![
                LinuxFolderAudienceAccount {
                    account: context.account.clone(),
                    display_name: None,
                    status: None,
                    is_local: true,
                },
                LinuxFolderAudienceAccount {
                    account: "e".repeat(64),
                    display_name: Some("Sam\nName".into()),
                    status: Some(centeral_sdk::protocol::ConnectionStatus::Connected),
                    is_local: false,
                },
            ],
            policy: None,
            policy_current: true,
            policy_prospective: true,
        };
        policy.accounts = audience.accounts.clone();
        policy.groups = audience.groups.clone();
        audience.policy = Some(policy);
        let mut projection = LinuxFolderProjection {
            context,
            phase: LinuxFolderPhase::Ready,
            selected_path: PathBuf::from("/selected/folder"),
            audience,
            device: Some(1),
            inode: Some(2),
            io_joined: false,
            provider_outputs_settled: false,
            announcement_incomplete: false,
            deferred_notification: None,
            error: None,
            issue: None,
        };
        let ui::AccessSummary::Current(summary) = audience_summary(&projection).unwrap() else {
            panic!("exact current policy must provide the typed audience");
        };
        assert!(summary.prospective);
        assert_eq!(summary.policy_revision, 3);
        assert_eq!(summary.linked_devices[0].name, "Laptop Name");
        assert_eq!(summary.linked_devices[0].id, "d".repeat(64));
        assert_eq!(summary.groups[0].name, "Readers");
        assert_eq!(summary.groups[0].id, "group1");
        assert_eq!(
            summary.accounts[1].display_name.as_deref(),
            Some("Sam Name")
        );
        assert_eq!(summary.accounts[1].rights.account, "e".repeat(64));
        assert!(
            !summary.accounts[1].rights.effective.read,
            "a connected resource-group writer must not be mislabeled a folder reader"
        );
        let original_policy = projection.audience.policy.as_ref().unwrap();
        assert_admitted_access_cancel_survives_view_completion(original_policy, &key, &summary);
        assert_additions_consent_and_cleanup(original_policy, &key, &summary);
        let original_choices = access_choices(original_policy).unwrap();
        assert_eq!(
            original_choices.policy,
            *original_policy.policy.as_ref().unwrap()
        );
        let mut changed_root = original_policy.clone();
        changed_root.mode = FolderPolicyMode::LifecycleChanged;
        changed_root.policy = None;
        for row in &mut changed_root.audience {
            row.sources.clear();
            row.requested = FolderRights {
                read: true,
                write: false,
            };
            row.effective = FolderRights::default();
        }
        changed_root.validate().unwrap();
        assert!(
            changed_root
                .audience
                .iter()
                .all(|row| !row.effective.read && !row.effective.write),
            "an unavailable root must not grant effective access"
        );
        let changed_choices = access_choices(&changed_root).unwrap();
        assert_eq!(changed_choices.policy.ceiling, FolderRights::default());
        assert!(
            changed_choices.policy.grants.is_empty(),
            "old-root grants must not seed a new root draft"
        );
        projection.audience.policy_current = false;
        assert_eq!(
            audience_summary(&projection).unwrap(),
            ui::AccessSummary::Unavailable(ui::Issue::Changed)
        );
        projection.audience.policy_current = true;
        let removed = projection.audience.accounts.pop().unwrap();
        assert!(
            audience_summary(&projection).is_err(),
            "different metadata epoch cannot name policy rows"
        );
        projection.audience.accounts.push(removed);
        projection
            .audience
            .policy
            .as_mut()
            .unwrap()
            .scope
            .target
            .export_revision += 1;
        assert!(audience_summary(&projection).is_err());
        projection
            .audience
            .policy
            .as_mut()
            .unwrap()
            .scope
            .target
            .export_revision -= 1;
        projection.audience.resource.resource_id = "different".into();
        assert!(audience_summary(&projection).is_err());
        projection.audience.resource = projection.context.resource.clone();
        projection.phase = LinuxFolderPhase::Sharing;
        projection.announcement_incomplete = true;
        let sharing = host_row(&projection).unwrap();
        assert_eq!(sharing.key, host_key(&projection.context));
        assert!(
            sharing.announcement_incomplete
                && sharing.stop_available
                && sharing.manage_access_available
        );
        assert!(
            !sharing.cleanup_pending && !sharing.notification_pending,
            "an incomplete announcement is not cleanup or durable Stop-notification debt"
        );
        projection.phase = LinuxFolderPhase::Stopped;
        projection.audience.policy_current = false;
        projection.io_joined = true;
        projection.provider_outputs_settled = true;
        let row = host_row(&projection).unwrap();
        assert!(
            !row.stop_available && !row.cleanup_pending && !row.announcement_incomplete,
            "the historical Start announcement cannot label a stopped export active"
        );
        assert!(host_review_available(false, false, false, false));
        assert!(!host_review_available(false, true, true, false));
        assert!(host_review_available(false, true, true, true));
        assert!(!host_review_available(true, true, true, true));
        assert!(!host_review_available(false, false, true, true));
    }

    fn assert_additions_consent_and_cleanup(
        policy: &FolderPolicyState,
        key: &ui::ShareKey,
        summary: &ui::AccessSnapshot,
    ) {
        let mut proposed = policy.clone();
        let draft = proposed.policy.as_mut().unwrap();
        draft.ceiling.write = true;
        draft.grants[0].rights.write = true;
        proposed.audience[0].requested.write = true;
        proposed.audience[0].sources[0].rights.write = true;
        // Read-v1 effective.write remains false even for an additions recipient.
        proposed.validate().unwrap();
        let reviewed = LinuxNewFileUploadReview {
            profile: upload::UploadProfile::LegacyV1,
            alternate_profile: None,
            recovery_anchor: None,
            new_file_only: true,
            max_file_bytes: upload::MAX_FILE_BYTES,
            max_receiving_bytes: upload::MAX_RECEIVING_BYTES,
            staging_name: ".centeral-upload-fixture".into(),
            audience: LinuxNewFileUploadAudience {
                policy: proposed.clone(),
                linked_devices: Vec::new(),
                prospective: true,
                accounts: proposed
                    .accounts
                    .iter()
                    .map(|account| centeral::service::LinuxNewFileUploadAccount {
                        account: account.account.clone(),
                        can_add_new_files: account.is_local,
                    })
                    .collect(),
            },
        };
        let additions = additions_summary(&reviewed.audience, key, &reviewed, false).unwrap();
        assert!(
            additions.current
                && additions.prospective
                && !additions.armed
                && additions.new_file_only
        );
        assert!(additions.accounts[0].can_add_new_files);
        assert!(
            !additions.accounts[1].can_add_new_files,
            "resource Write alone must not be promoted to current additions eligibility"
        );
        assert!(
            additions
                .policy
                .audience
                .iter()
                .all(|row| !row.effective.write)
        );
        let mut foreign = key.clone();
        foreign.revision += 1;
        assert!(additions_summary(&reviewed.audience, &foreign, &reviewed, false).is_err());
        assert!(
            additions_summary(&reviewed.audience, key, &reviewed, true).is_err(),
            "a prospective review cannot be presented as an armed export"
        );
        let mut changed = reviewed.audience.clone();
        changed.accounts.pop();
        assert!(additions_summary(&changed, key, &reviewed, false).is_err());

        let id = OpaqueId::new();
        let confirmation = OpaqueId::new();
        let mut initial = view();
        initial.screen = ui::Screen::Review(ui::Review {
            id,
            key: key.clone(),
            name: "Shared folder".into(),
            local_path: "/selected/folder".into(),
            recipients: ui::AccessSummary::Current(summary.clone()),
            purpose: ui::ReviewPurpose::StartSharing,
            access: Some(access_choices(policy).unwrap()),
            additions: Some(ui::AdditionsPreparation::Available {
                policy_revision: policy.revision,
                prepare_available: true,
            }),
            phase: ui::ExportPhase::Ready,
            start_available: true,
            cancel_available: true,
        });
        let (owner, mut commands) = controller(initial);
        let prepare = ui::Operation::PrepareAdditions {
            review: id,
            share: key.clone(),
            policy: proposed.policy.clone().unwrap(),
        };
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: owner.snapshot().revision,
                operation: prepare.clone(),
            })
            .unwrap();
        let pending = owner.snapshot();
        assert!(!admissible(&pending, &prepare));
        assert!(!admissible(
            &pending,
            &ui::Operation::Start {
                review: id,
                share: key.clone()
            }
        ));
        let cancel = ui::Operation::CancelReview {
            review: id,
            share: key.clone(),
        };
        assert!(admissible(&pending, &cancel));
        owner
            .dispatch(ui::Intent {
                scope: owner.scope(),
                projection_revision: pending.revision,
                operation: cancel.clone(),
            })
            .unwrap();
        assert_eq!(commands.try_recv().unwrap().operation, prepare);
        assert_eq!(commands.try_recv().unwrap().operation, cancel);
        // Model the actual successful completion with every action enabled.
        // A previously admitted Cancel must still suppress this new observation.
        owner.publish(|p| {
            let ui::Screen::Review(r) = &mut p.screen else {
                panic!("review");
            };
            r.phase = ui::ExportPhase::Ready;
            r.cancel_available = true;
            r.start_available = true;
            r.access.as_mut().unwrap().preview_available = true;
            r.additions = Some(ui::AdditionsPreparation::Prepared {
                confirmation,
                policy: proposed.policy.clone().unwrap(),
                audience: Box::new(additions.clone()),
                start_available: true,
            });
        });
        let after = owner.snapshot();
        assert!(!admissible(
            &after,
            &ui::Operation::StartAdditions {
                review: id,
                share: key.clone(),
                confirmation
            }
        ));
        assert!(!admissible(
            &after,
            &ui::Operation::Start {
                review: id,
                share: key.clone()
            }
        ));
        assert!(
            matches!(&after.screen, ui::Screen::Review(r) if r.phase == ui::ExportPhase::Stopping
            && !r.cancel_available && r.access.as_ref().is_some_and(|a| !a.preview_available))
        );

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("requester");
        let mut ledger = Ledger::open(&path, &key.account_id).unwrap();
        ledger.begin_upload(policy, root.path()).unwrap();
        ledger.prepared_upload(&reviewed).unwrap();
        let old_journal = ledger.state.host_upload.as_ref().unwrap();
        assert!(
            !serde_json::to_value(old_journal)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("alternate_profile")
        );
        let approved = upload::UploadApproval::with_large_chunks();
        let base = approved.base();
        let alternate = approved.alternate().unwrap();
        assert_eq!(
            retained_upload_approval(base, Some(alternate))
                .unwrap()
                .for_requested(&base)
                .unwrap(),
            base
        );
        assert_eq!(
            retained_upload_approval(base, Some(alternate))
                .unwrap()
                .for_requested(&alternate)
                .unwrap(),
            alternate
        );
        assert!(
            retained_upload_approval(base, None)
                .unwrap()
                .for_requested(&alternate)
                .is_err()
        );
        assert!(retained_upload_approval(base, Some(upload::UploadProfile::streaming())).is_err());
        assert!(
            retained_upload_approval(upload::UploadProfile::LegacyV1, Some(alternate)).is_err()
        );
        assert!(
            ledger.begin_upload(policy, root.path()).is_err(),
            "unresolved original cannot be replaced"
        );
        let receipt = centeral::service::LinuxUploadReceipt {
            profile: upload::UploadProfile::LegacyV1,
            session: "original-session".into(),
            peer_account: key.account_id.clone(),
            receipt: upload::Receipt {
                operation: 1,
                intent: upload::Intent {
                    parent: "root".into(),
                    name: "new-file.txt".into(),
                    size: 0,
                    sha256: "e".repeat(64),
                },
                bytes: 0,
                sha256: "e".repeat(64),
                phase: upload::Phase::Committed,
            },
        };
        let cleanup = LinuxNewFileUploadCleanup {
            storage_entered: true,
            staging_retired: false,
            recovery_locator: Some(reviewed.staging_name.clone()),
            receipts: vec![receipt.clone()],
        };
        ledger.consume_upload_results(&cleanup).unwrap();
        drop(ledger);
        // Reopen proves durability before the caller may send any original ACK.
        let mut retained = Ledger::open(&path, &key.account_id).unwrap();
        let saved = retained.state.host_upload.as_ref().unwrap();
        assert!(retained.upload_pending());
        assert_eq!(saved.consumed[0].receipt, receipt.receipt);
        assert_eq!(saved.consumed[0].session, receipt.session);
        let recovery = saved.recovery_row();
        assert!(
            !recovery.stop_available
                && !recovery.manage_access_available
                && recovery.cleanup_pending
        );
        assert!(recovery.additions.is_none());
        let mut changed = cleanup.clone();
        changed.receipts[0].receipt.intent.name = "different.txt".into();
        assert!(retained.consume_upload_results(&changed).is_err());
        let empty_but_unretired = LinuxNewFileUploadCleanup {
            receipts: Vec::new(),
            ..cleanup.clone()
        };
        assert!(
            upload_cleanup_summary(&empty_but_unretired).cleanup_pending,
            "empty receipts cannot prove staging directory retirement"
        );
        assert!(retained.finish_upload(&empty_but_unretired).is_err());
        let retired = LinuxNewFileUploadCleanup {
            staging_retired: true,
            recovery_locator: None,
            receipts: Vec::new(),
            ..cleanup
        };
        retained.consume_upload_results(&retired).unwrap();
        assert!(!upload_cleanup_summary(&retired).cleanup_pending);
        retained.finish_upload(&retired).unwrap();
        drop(retained);
        let reopened = Ledger::open(&path, &key.account_id).unwrap();
        assert!(!reopened.upload_pending());
        assert_eq!(
            reopened.state.host_upload.as_ref().unwrap().consumed.len(),
            1,
            "retirement preserves the exact locally consumed receipt"
        );
    }

    fn assert_admitted_access_cancel_survives_view_completion(
        policy: &FolderPolicyState,
        key: &ui::ShareKey,
        summary: &ui::AccessSnapshot,
    ) {
        for operation_kind in 0..3 {
            let editor = OpaqueId::new();
            let review = OpaqueId::new();
            let preview = OpaqueId::new();
            let mut initial = view();
            initial.screen = ui::Screen::Review(ui::Review {
                id: review,
                key: key.clone(),
                name: "Shared folder".into(),
                local_path: "/selected/folder".into(),
                recipients: ui::AccessSummary::Current(summary.clone()),
                purpose: ui::ReviewPurpose::ManageAccess {
                    editor,
                    preview: Some(preview),
                    recovery: operation_kind == 1,
                    apply_available: operation_kind == 2,
                },
                access: Some(access_choices(policy).unwrap()),
                additions: None,
                phase: ui::ExportPhase::Ready,
                start_available: false,
                cancel_available: true,
            });
            let (controller, mut commands) = controller(initial);
            let operation = match operation_kind {
                0 => ui::Operation::PreviewAccess {
                    review,
                    share: key.clone(),
                    policy: policy.policy.clone().unwrap(),
                },
                1 => ui::Operation::ReloadAccess {
                    review,
                    share: key.clone(),
                },
                _ => ui::Operation::ApplyAccess {
                    review,
                    share: key.clone(),
                    preview,
                },
            };
            controller
                .dispatch(ui::Intent {
                    scope: controller.scope(),
                    projection_revision: controller.snapshot().revision,
                    operation: operation.clone(),
                })
                .unwrap();
            let pending = controller.snapshot();
            assert!(
                matches!(&pending.screen, ui::Screen::Review(r) if r.cancel_available
                && matches!(r.phase, ui::ExportPhase::Opening))
            );
            assert!(
                !admissible(&pending, &operation),
                "the same pending Preview/Get/Apply cannot queue twice"
            );
            let cancel = ui::Operation::CancelAccess {
                review,
                editor,
                share: key.clone(),
            };
            controller
                .dispatch(ui::Intent {
                    scope: controller.scope(),
                    projection_revision: pending.revision,
                    operation: cancel.clone(),
                })
                .unwrap();
            assert!(
                !admissible(&controller.snapshot(), &cancel),
                "one admitted Cancel disables a duplicate"
            );
            assert_eq!(commands.try_recv().unwrap().operation, operation);
            let queued = commands.try_recv().unwrap().operation;
            assert_eq!(queued, cancel);
            assert!(commands.try_recv().is_err());
            let new_view = OpaqueId::new();
            let mut owner = Some(AccessOwner {
                editor,
                review: new_view,
                key: key.clone(),
                current: policy.clone(),
                preview: None,
            });
            if operation_kind == 2 {
                // A successful Apply has already committed and closed this editor.
                owner = None;
                controller.publish(|p| p.screen = ui::Screen::Overview);
            } else {
                controller.publish(|p| {
                    let ui::Screen::Review(r) = &mut p.screen else {
                        panic!("review");
                    };
                    r.id = new_view;
                    r.phase = ui::ExportPhase::Ready;
                    r.cancel_available = true;
                    r.access.as_mut().unwrap().preview_available = true;
                    r.purpose = ui::ReviewPurpose::ManageAccess {
                        editor,
                        preview: (operation_kind == 0).then_some(preview),
                        recovery: false,
                        apply_available: operation_kind == 0,
                    };
                });
                let completed = controller.snapshot();
                assert!(
                    matches!(&completed.screen, ui::Screen::Review(r) if !r.cancel_available
                    && r.access.as_ref().is_some_and(|choices| !choices.preview_available)
                    && matches!(r.purpose, ui::ReviewPurpose::ManageAccess { apply_available: false, .. }))
                );
                for action in [
                    ui::Operation::PreviewAccess {
                        review: new_view,
                        share: key.clone(),
                        policy: policy.policy.clone().unwrap(),
                    },
                    ui::Operation::ApplyAccess {
                        review: new_view,
                        share: key.clone(),
                        preview,
                    },
                    ui::Operation::ReloadAccess {
                        review: new_view,
                        share: key.clone(),
                    },
                    ui::Operation::CancelAccess {
                        review: new_view,
                        editor,
                        share: key.clone(),
                    },
                ] {
                    assert!(
                        !admissible(&completed, &action),
                        "completion revived an action after Cancel admission: {action:?}"
                    );
                }
            }
            let ui::Operation::CancelAccess {
                editor: admitted_editor,
                share,
                ..
            } = queued
            else {
                panic!("cancel");
            };
            settle_admitted_access_cancel(&controller, &mut owner, admitted_editor, &share);
            assert!(owner.is_none());
            assert!(controller.cancelled_access.lock().unwrap().is_none());
            assert!(matches!(controller.snapshot().screen, ui::Screen::Overview));
            assert_eq!(controller.snapshot().catalog, ui::CatalogState::Ready);
            // An old accepted close cannot dismiss a later editor, even for the same share.
            let replacement = OpaqueId::new();
            owner = Some(AccessOwner {
                editor: replacement,
                review: new_view,
                key: key.clone(),
                current: policy.clone(),
                preview: None,
            });
            controller.publish(|p| {
                p.screen = ui::Screen::Review(ui::Review {
                    id: new_view,
                    key: key.clone(),
                    name: "Replacement editor".into(),
                    local_path: "/selected/folder".into(),
                    recipients: ui::AccessSummary::Current(summary.clone()),
                    purpose: ui::ReviewPurpose::ManageAccess {
                        editor: replacement,
                        preview: None,
                        recovery: false,
                        apply_available: false,
                    },
                    access: Some(access_choices(policy).unwrap()),
                    additions: None,
                    phase: ui::ExportPhase::Ready,
                    start_available: false,
                    cancel_available: true,
                })
            });
            let before = controller.snapshot();
            settle_admitted_access_cancel(&controller, &mut owner, admitted_editor, &share);
            assert_eq!(owner.as_ref().unwrap().editor, replacement);
            assert_eq!(
                controller.snapshot(),
                before,
                "obsolete cancellation cannot publish errors on a replacement screen"
            );
        }
    }
}

#[cfg(test)]
#[path = "shared_folders_cleanup_tests.rs"]
mod cleanup_tests;
