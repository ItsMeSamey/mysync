//! Owned Linux read-only adapter. Selection is an internal explicit UI/fixture action;
//! resource metadata, an IPC app ID, or a display projection cannot approve a root.
//! Root IO and Provider output are separate owners. Cancellation never drops a join.
use super::{folder_read::ApprovedExport, folder_read_linux_io as io, *};
use centeral_sdk::live_folder::{
    self as wire, FolderReadFailure, FolderReadOperation, FolderReadResult, FolderReadTicket,
};
use std::{
    path::PathBuf,
    sync::{
        Mutex as SyncMutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::task::JoinHandle;

type Result<T> = std::result::Result<T, String>;
#[path = "folder_empty_recovery.rs"]
mod empty_recovery;
#[path = "folder_read_linux_host.rs"]
mod host;
#[path = "folder_upload_linux.rs"]
mod upload;
pub use empty_recovery::{EmptyRecoveryClosure, EmptyUploadRecovery};
#[cfg(test)]
#[path = "folder_recovery_inspection_fixture.rs"]
mod recovery_inspection_fixture;
pub use upload::{
    LocalUploadReceipt, NewFileUploadAccount, NewFileUploadAudience, NewFileUploadCleanup,
    NewFileUploadReview,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    pub export_id: String,
    pub revision: u64,
    pub account: String,
    pub device: String,
    pub app: String,
    pub resource: ResourceKey,
    pub public_key: String,
}
impl From<&ApprovedExport> for Context {
    fn from(value: &ApprovedExport) -> Self {
        Self {
            export_id: value.id.clone(),
            revision: value.revision,
            account: value.account.clone(),
            device: value.device.clone(),
            app: value.app.clone(),
            resource: value.resource.clone(),
            public_key: value.public_key.clone(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Opening,
    Ready,
    Sharing,
    Stopping,
    Stopped,
    Failed,
}
use super::folder_read_audience::capture as audience;
pub use super::folder_read_audience::{
    FolderAudience as Audience, FolderAudienceAccount as AudienceAccount,
    FolderAudienceDevice as AudienceDevice,
};
fn confirm_audience(state: &ServiceState, owner: &Owner) -> Result<()> {
    super::folder_read_audience::confirm(state, &owner.approved, &owner.audience)?;
    let root = owner
        .policy_root
        .lock()
        .map_err(|_| "Folder policy root unavailable")?
        .clone();
    let intent = owner
        .policy_intent
        .lock()
        .map_err(|_| "Folder policy review unavailable")?
        .clone();
    let actual = super::folder_read_policy::prospective(
        state,
        &owner.provider_instance,
        &owner.approved,
        root.as_deref(),
        intent.as_ref(),
    )?;
    let expected = owner
        .projection
        .lock()
        .map_err(|_| "Folder review unavailable")?
        .audience
        .policy
        .clone();
    if expected.as_ref() != Some(&actual) {
        return Err("Folder policy changed; review access again".into());
    }
    Ok(())
}
#[derive(Clone, Debug)]
pub struct Projection {
    pub context: Context,
    pub phase: Phase,
    pub selected_path: PathBuf,
    pub audience: Audience,
    pub device: Option<u64>,
    pub inode: Option<u64>,
    pub io_joined: bool,
    pub provider_outputs_settled: bool,
    /// An incomplete initial announcement for this exact live Context. False
    /// does not prove discovery, delivery or acknowledgment by another device.
    pub announcement_incomplete: bool,
    pub deferred_notification: Option<super::folder_stop_notification::PendingWithdrawal>,
    pub error: Option<String>,
    pub issue: Option<FolderReadFailure>,
}
#[derive(Clone, Debug, Default)]
pub struct Closure {
    pub io_joined: bool,
    pub provider_outputs_settled: bool,
    pub errors: Vec<String>,
    pub deferred_notification: Option<super::folder_stop_notification::PendingWithdrawal>,
    pub local_upload_cleanup_complete: bool,
    opening_failure: Option<OpeningFailure>,
}
#[derive(Clone, Debug)]
struct OpeningFailure {
    owner: std::sync::Weak<Owner>,
    job: std::sync::Weak<Job>,
    error_index: usize,
    diagnostic: String,
}
/// An already observed, normally joined opening failure of this exact review.
/// It cannot acknowledge Start, cleanup, or lost-worker failures.
pub struct FailedOpeningCancellation {
    owner: Arc<Owner>,
    job: Arc<Job>,
}
impl FailedOpeningCancellation {
    pub fn acknowledge(self, closure: &mut Closure) -> Option<String> {
        let failure = closure.opening_failure.as_ref()?;
        if !closure.can_release_current_owner()
            || self.owner.approved_committed.load(Ordering::Acquire)
            || self.owner.starting.lock().ok()?.is_some()
            || !failure
                .owner
                .upgrade()
                .is_some_and(|owner| Arc::ptr_eq(&owner, &self.owner))
            || !failure
                .job
                .upgrade()
                .is_some_and(|job| Arc::ptr_eq(&job, &self.job))
            || closure.errors.get(failure.error_index) != Some(&failure.diagnostic)
        {
            return None;
        }
        let index = failure.error_index;
        closure.opening_failure = None;
        Some(closure.errors.remove(index))
    }
}
impl Closure {
    pub fn is_closed(&self) -> bool {
        self.io_joined && self.provider_outputs_settled
    }
    pub fn can_finish_local_cleanup(&self) -> bool {
        self.io_joined && (self.provider_outputs_settled || self.deferred_notification.is_some())
    }
    pub fn can_release_current_owner(&self) -> bool {
        self.can_finish_local_cleanup() && self.local_upload_cleanup_complete
    }
}

/// Poll the original handle in place. Ordinary read failures are data, whereas a
/// panic may have lost a nested blocking-job handle and remains ownership debt.
struct Job {
    handle: Mutex<Option<JoinHandle<Result<()>>>>,
    result: SyncMutex<Option<(bool, Result<()>)>>,
}
impl Job {
    fn new(handle: JoinHandle<Result<()>>) -> Arc<Self> {
        Arc::new(Self {
            handle: Mutex::new(Some(handle)),
            result: SyncMutex::new(None),
        })
    }
    async fn join(&self) -> (bool, Result<()>) {
        let mut handle = self.handle.lock().await;
        if let Ok(result) = self.result.lock()
            && let Some(result) = result.as_ref()
        {
            return result.clone();
        }
        let Some(original) = handle.as_mut() else {
            return (
                false,
                Err("Shared folder worker outcome unavailable".into()),
            );
        };
        let result = match original.await {
            Ok(value) => (true, value),
            Err(_) => (
                false,
                Err("Shared folder worker ownership remains unresolved".into()),
            ),
        };
        *handle = None;
        if let Ok(mut saved) = self.result.lock() {
            *saved = Some(result.clone());
        }
        result
    }
}
struct ReadJob {
    ticket: FolderReadTicket,
    stop: Arc<AtomicBool>,
    job: Arc<Job>,
}
#[derive(Clone)]
struct ProviderPlan {
    service: CenteralService,
    approved: ApprovedExport,
    retired: Arc<SyncMutex<Option<super::folder_stop_notification::WithdrawalOutcome>>>,
}
impl ProviderPlan {
    async fn cleanup(&self) -> Result<()> {
        *self
            .retired
            .lock()
            .map_err(|_| "Original local retirement proof unavailable")? = None;
        let outputs = self
            .service
            .stop_and_join_folder_export(
                &self.approved.app,
                &self.approved.id,
                self.approved.revision,
            )
            .await;
        // Withdraw access even if a local output failed, but that failure can
        // never produce a releasable local-retirement proof.
        let withdrawal = self.service.withdraw_folder_export(&self.approved).await;
        match (outputs, withdrawal) {
            (Ok(()), Ok(outcome)) => {
                *self
                    .retired
                    .lock()
                    .map_err(|_| "Original local retirement proof unavailable")? = Some(outcome);
                Ok(())
            }
            (left, right) => Err(left
                .err()
                .into_iter()
                .chain(right.err())
                .collect::<Vec<_>>()
                .join("; ")),
        }
    }
}
#[cfg(test)]
struct HostCleanupTestGate {
    session: String,
    entered: tokio::sync::oneshot::Sender<()>,
    released: tokio::sync::oneshot::Receiver<()>,
}
#[cfg(test)]
struct HostSessionRetirementObservation {
    session: String,
    admitted: tokio::sync::oneshot::Sender<Arc<Job>>,
}
/// Observes an original hosted cleanup job; cannot admit or replace one.
#[cfg(test)]
pub(super) struct HostSessionRetirementObserver {
    admitted: tokio::sync::oneshot::Receiver<Arc<Job>>,
}
#[cfg(test)]
impl HostSessionRetirementObserver {
    pub(super) async fn join(self) -> Result<()> {
        let job = self
            .admitted
            .await
            .map_err(|_| "Original hosted session cleanup was not observed")?;
        // Cancellation drops only this observation. The host and maintenance
        // map retain the same job, whose actual handle is joined in place.
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Original hosted session cleanup ownership remains unresolved".into());
        }
        result
    }
}
struct Owner {
    #[cfg(test)]
    diagnostic_owner: u64,
    #[cfg(test)]
    host_cleanup_test_gate: SyncMutex<Option<HostCleanupTestGate>>,
    #[cfg(test)]
    host_session_retirement_observation: SyncMutex<Option<HostSessionRetirementObservation>>,
    approved: ApprovedExport,
    audience: Audience,
    provider_instance: String,
    policy_root: SyncMutex<Option<String>>,
    policy_initial: SyncMutex<Option<centeral_sdk::live_folder_policy::FolderPolicyState>>,
    policy_intent: SyncMutex<Option<centeral_sdk::live_folder_policy::FolderPolicyUpdate>>,
    registry: std::sync::Weak<Registry>,
    first_review: bool,
    previous_owner: SyncMutex<Option<Arc<Owner>>>,
    stop: Arc<AtomicBool>,
    signal: watch::Sender<bool>,
    root: Arc<SyncMutex<Option<io::Root>>>,
    projection: SyncMutex<Projection>,
    opening: SyncMutex<Option<Arc<Job>>>,
    starting: SyncMutex<Option<Arc<Job>>>,
    hosting: SyncMutex<Option<Arc<Job>>>,
    approved_committed: AtomicBool,
    provider_stop: SyncMutex<Option<Arc<Job>>>,
    provider_plan: SyncMutex<Option<ProviderPlan>>,
    provider_retired: Arc<SyncMutex<Option<super::folder_stop_notification::WithdrawalOutcome>>>,
    provider_first_error: SyncMutex<Option<String>>,
    reads: SyncMutex<BTreeMap<String, Arc<ReadJob>>>,
    maintenance: SyncMutex<BTreeMap<String, Arc<Job>>>,
    upload_preparing: SyncMutex<Option<Arc<Job>>>,
    upload_intent: SyncMutex<Option<centeral_sdk::live_folder_policy::FolderPolicyUpdate>>,
    upload_store: Arc<SyncMutex<Option<super::folder_upload_linux_io::Store>>>,
    upload_jobs: SyncMutex<BTreeMap<(String, u64), Arc<Job>>>,
    upload_requests: SyncMutex<BTreeMap<String, u64>>,
    upload_cleanup: SyncMutex<Option<Arc<Job>>>,
    upload_ack: SyncMutex<Option<(LocalUploadReceipt, Arc<Job>)>>,
    upload_first_error: SyncMutex<Option<String>>,
    admission: SyncMutex<bool>,
    lifecycle: SyncMutex<bool>,
    close_gate: Mutex<()>,
}
// Only the LIB test graph emits these observations. Main's dependency builds
// this module without cfg(test); no fixture-facing service API is introduced.
#[cfg(test)]
mod maintenance_diagnostic {
    use super::Owner;
    use sha2::{Digest as _, Sha256};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
    static EMITTED: AtomicUsize = AtomicUsize::new(0);
    const MAX_EVENTS: usize = 128;

    pub(super) fn next_owner() -> u64 {
        NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn emit(owner: &Owner, event: &'static str, details: serde_json::Value) {
        let Ok(index) = EMITTED.try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            (next <= MAX_EVENTS).then_some(next + 1)
        }) else {
            return;
        };
        if index == MAX_EVENTS {
            eprintln!(
                "shared_folder_owner_diagnostic={}",
                serde_json::json!({
                    "schema": 1, "event": "overflow", "maximum_events": MAX_EVENTS
                })
            );
            return;
        }
        // The ordinal identifies this actual Owner, including replacement reviews
        // that reuse an export revision. It is not an address or a capability.
        eprintln!(
            "shared_folder_owner_diagnostic={}",
            serde_json::json!({
                "schema": 1, "event": event, "emission_index": index,
                "owner": owner.diagnostic_owner, "export_id": owner.approved.id,
                "export_revision": owner.approved.revision, "details": details
            })
        );
    }

    pub(super) fn key_fingerprint(key: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(b"centeral-owned-maintenance-diagnostic-v1\0");
        hash.update(key.as_bytes());
        hex::encode(hash.finalize())
    }

    pub(super) fn operation(key: &str) -> &'static str {
        if key.starts_with("session-") {
            "release_closed_session"
        } else if key.starts_with("copy-") {
            "cleanup_copy"
        } else if key == "upload-recovery-inspection" {
            "inspect_upload_recovery"
        } else {
            "fixture_or_other"
        }
    }
}
impl Owner {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.signal.send_replace(true);
        if let Ok(reads) = self.reads.lock() {
            for read in reads.values() {
                read.stop.store(true, Ordering::Release);
            }
        }
        if let Ok(mut view) = self.projection.lock()
            && view.phase != Phase::Stopped
        {
            view.phase = Phase::Stopping;
        }
    }
    fn projection(&self) -> Result<Projection> {
        self.projection
            .lock()
            .map(|value| value.clone())
            .map_err(|_| "Shared folder state unavailable".into())
    }
    fn maintenance_job(&self, key: &str, start: impl FnOnce() -> Arc<Job>) -> Result<Arc<Job>> {
        let sealed = self
            .lifecycle
            .lock()
            .map_err(|_| "Shared folder cleanup admission unavailable")?;
        let mut admission = self
            .admission
            .lock()
            .map_err(|_| "Shared folder admission unavailable")?;
        let mut jobs = self
            .maintenance
            .lock()
            .map_err(|_| "Shared folder cleanup unavailable")?;
        if let Some(job) = jobs.get(key) {
            return Ok(job.clone());
        }
        if *sealed || *admission || jobs.len() >= wire::MAX_TICKETS {
            #[cfg(test)]
            maintenance_diagnostic::emit(
                self,
                "maintenance_refused",
                serde_json::json!({
                    "operation": maintenance_diagnostic::operation(key),
                    "key_fingerprint": maintenance_diagnostic::key_fingerprint(key),
                    "sealed": *sealed, "busy": *admission,
                    "capacity_reached": jobs.len() >= wire::MAX_TICKETS,
                    "maintenance_jobs": jobs.len(), "maximum_jobs": wire::MAX_TICKETS
                }),
            );
            return Err("Original shared folder worker remains active or cleanup is sealed".into());
        }
        *admission = true;
        let job = start();
        jobs.insert(key.to_owned(), job.clone());
        Ok(job)
    }
    // This is continuation of the one retained host pump, not admission of
    // another public cleanup operation. Stop joins that host before taking the
    // final maintenance snapshot, so this exact child remains owned after seal.
    fn host_session_retirement(
        self: &Arc<Self>,
        host: &host::SessionRetirement,
        session: &str,
    ) -> Result<Arc<Job>> {
        if !host.owns(self) {
            return Err("Original shared folder host changed".into());
        }
        let _lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| "Shared folder cleanup admission unavailable")?;
        let mut admission = self
            .admission
            .lock()
            .map_err(|_| "Shared folder admission unavailable")?;
        let mut jobs = self
            .maintenance
            .lock()
            .map_err(|_| "Shared folder cleanup unavailable")?;
        let key = format!("session-{session}");
        if let Some(job) = jobs.get(&key) {
            return Ok(job.clone());
        }
        if *admission || jobs.len() >= wire::MAX_TICKETS {
            return Err("Original shared folder worker remains active or cleanup is sealed".into());
        }
        *admission = true;
        let owner = self.clone();
        let session = session.to_owned();
        let job = Job::new(tokio::spawn(async move {
            let result = async {
                // Reservation precedes this fresh snapshot. Public read
                // registration takes the same admission/lifecycle locks, so a
                // read cannot slip between the snapshot and handle retirement.
                let reads = owner
                    .reads
                    .lock()
                    .map_err(|_| "Shared folder reads unavailable")?
                    .values()
                    .filter(|read| read.ticket.session_id == session)
                    .cloned()
                    .collect::<Vec<_>>();
                for read in reads {
                    read.stop.store(true, Ordering::Release);
                    if !read.job.join().await.0 {
                        return Err("Original shared folder IO remains owned".into());
                    }
                }
                let root = owner.root.clone();
                tokio::task::spawn_blocking(move || {
                    let mut root = root
                        .lock()
                        .map_err(|_| "Shared folder root unavailable".to_owned())?;
                    if let Some(root) = root.as_mut() {
                        root.forget_session(&session);
                    }
                    Ok(())
                })
                .await
                .map_err(|_| "Shared folder cleanup worker failed".to_owned())
                .and_then(|value| value)
            }
            .await;
            if let Ok(mut admission) = owner.admission.lock() {
                *admission = false;
            }
            result
        }));
        jobs.insert(key, job.clone());
        Ok(job)
    }
    // Both callers retain close_gate through the final projection publication.
    async fn join_io_locked(&self) -> Closure {
        self.stop();
        let mut closure = Closure {
            io_joined: true,
            ..Closure::default()
        };
        // A cancelled retry must not leave an earlier joined observation true
        // while its retained replacement cleanup job is still running.
        match self.projection.lock() {
            Ok(mut view) => view.io_joined = false,
            Err(_) => {
                closure.io_joined = false;
                closure
                    .errors
                    .push("Shared folder closure observation unavailable".into());
            }
        }
        // Registration takes this same lock. Once sealed, new public IO/cleanup
        // is rejected. The retained host may finish its own session retirement;
        // that host is joined before the maintenance snapshot below.
        match self.lifecycle.lock() {
            Ok(mut sealed) => *sealed = true,
            Err(_) => {
                closure.io_joined = false;
                closure
                    .errors
                    .push("Shared folder admission ownership unavailable".into());
            }
        }
        let starting = match self.starting.lock() {
            Ok(value) => value.clone(),
            Err(_) => {
                closure.io_joined = false;
                closure
                    .errors
                    .push("Shared folder Start ownership unavailable".into());
                None
            }
        };
        if let Some(starting) = starting {
            let (joined, result) = starting.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let hosting = match self.hosting.lock() {
            Ok(value) => value.clone(),
            Err(_) => {
                closure.io_joined = false;
                closure
                    .errors
                    .push("Shared folder host ownership unavailable".into());
                None
            }
        };
        if let Some(hosting) = hosting {
            let (joined, result) = hosting.join().await;
            #[cfg(test)]
            maintenance_diagnostic::emit(
                self,
                "hosting_join_observed",
                serde_json::json!({
                    "joined": joined, "result_ok": result.is_ok()
                }),
            );
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let opening = match self.opening.lock() {
            Ok(value) => value.clone(),
            Err(_) => {
                closure.io_joined = false;
                closure
                    .errors
                    .push("Shared folder opening ownership unavailable".into());
                None
            }
        };
        if let Some(opening) = opening {
            let (joined, result) = opening.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                if joined {
                    closure.opening_failure = self
                        .registry
                        .upgrade()
                        .and_then(|registry| {
                            registry
                                .owners
                                .lock()
                                .ok()
                                .and_then(|owners| owners.get(&self.approved.id).cloned())
                        })
                        .filter(|owner| std::ptr::eq(owner.as_ref(), self))
                        .map(|owner| OpeningFailure {
                            owner: Arc::downgrade(&owner),
                            job: Arc::downgrade(&opening),
                            error_index: closure.errors.len(),
                            diagnostic: error.clone(),
                        });
                }
                closure.errors.push(error);
            }
        }
        let preparing = match self.upload_preparing.lock() {
            Ok(value) => value.clone(),
            Err(_) => {
                closure.io_joined = false;
                None
            }
        };
        if let Some(job) = preparing {
            let (joined, result) = job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let uploads = match self.upload_jobs.lock() {
            Ok(value) => value.values().cloned().collect::<Vec<_>>(),
            Err(_) => {
                closure.io_joined = false;
                Vec::new()
            }
        };
        for job in uploads {
            let (joined, result) = job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let cleanup = match self.upload_cleanup.lock() {
            Ok(mut original) => {
                let previous = original
                    .as_ref()
                    .and_then(|job| job.result.lock().ok().and_then(|value| value.clone()));
                if let Some((true, Err(failure))) = previous {
                    if let Ok(mut first) = self.upload_first_error.lock()
                        && first.is_none()
                    {
                        *first = Some(failure);
                    }
                    *original = None;
                }
                if original.is_none() {
                    let store = self.upload_store.clone();
                    *original = Some(Job::new(tokio::spawn(async move {
                        tokio::task::spawn_blocking(move || {
                            let mut store = store
                                .lock()
                                .map_err(|_| "Original upload storage unavailable")?;
                            if let Some(store) = store.as_mut() {
                                store.stop()?;
                            }
                            Ok(())
                        })
                        .await
                        .map_err(|_| "Upload cleanup worker ownership unresolved".to_owned())
                        .and_then(|value| value)
                    })));
                }
                original.clone()
            }
            Err(_) => {
                closure.io_joined = false;
                None
            }
        };
        if let Some(job) = cleanup {
            let (joined, result) = job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        if let Ok(first) = self.upload_first_error.lock()
            && let Some(failure) = first.as_ref()
        {
            closure.errors.push(failure.clone());
        }
        let acknowledgement = match self.upload_ack.lock() {
            Ok(value) => value.as_ref().map(|(_, job)| job.clone()),
            Err(_) => {
                closure.io_joined = false;
                None
            }
        };
        if let Some(job) = acknowledgement {
            let (joined, result) = job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let reads = match self.reads.lock() {
            Ok(reads) => reads.values().cloned().collect::<Vec<_>>(),
            Err(_) => {
                closure.io_joined = false;
                Vec::new()
            }
        };
        for read in reads {
            let (joined, result) = read.job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        let maintenance = match self.maintenance.lock() {
            Ok(jobs) => jobs.values().cloned().collect::<Vec<_>>(),
            Err(_) => {
                closure.io_joined = false;
                Vec::new()
            }
        };
        for job in maintenance {
            let (joined, result) = job.join().await;
            closure.io_joined &= joined;
            if let Err(error) = result {
                closure.errors.push(error);
            }
        }
        if closure.io_joined {
            match self.root.lock() {
                Ok(mut root) => {
                    *root = None;
                }
                Err(_) => closure.io_joined = false,
            }
        }
        let mut provider_known = true;
        let mut provider = match self.provider_stop.lock() {
            Ok(value) => value.clone(),
            Err(_) => {
                provider_known = false;
                closure
                    .errors
                    .push("Shared folder Provider cleanup ownership unavailable".into());
                None
            }
        };
        // A later explicit cleanup call may retry only a previously joined Err.
        // Pending or panicked jobs are never replaced; the first failure stays.
        let deferred = self.provider_retired.lock().ok().is_some_and(|value| {
            matches!(
                value.as_ref(),
                Some(
                    super::folder_stop_notification::WithdrawalOutcome::Published {
                        pending: Some(_)
                    }
                )
            )
        });
        let retry = provider.as_ref().is_some_and(|job| {
            job.result.lock().is_ok_and(|value| {
                matches!(value.as_ref(), Some((true, Err(_))))
                    || deferred && matches!(value.as_ref(), Some((true, Ok(()))))
            })
        });
        if retry {
            let plan = match self.provider_plan.lock() {
                Ok(value) => value.clone(),
                Err(_) => {
                    provider_known = false;
                    closure
                        .errors
                        .push("Shared folder cleanup plan ownership unavailable".into());
                    None
                }
            };
            if let Some(plan) = plan {
                match self.provider_stop.lock() {
                    Ok(mut original) => {
                        let job = Job::new(tokio::spawn(async move { plan.cleanup().await }));
                        *original = Some(job.clone());
                        provider = Some(job);
                    }
                    Err(_) => {
                        provider_known = false;
                        closure
                            .errors
                            .push("Shared folder Provider cleanup ownership unavailable".into());
                    }
                }
            } else {
                provider_known = false;
            }
        }
        if let Some(provider) = provider {
            let (joined, result) = provider.join().await;
            #[cfg(test)]
            maintenance_diagnostic::emit(
                self,
                "provider_join_observed",
                serde_json::json!({
                    "joined": joined, "result_ok": result.is_ok(), "provider_known": provider_known,
                    "approved_committed": self.approved_committed.load(Ordering::Acquire)
                }),
            );
            if provider_known && joined && result.is_ok() {
                match self.provider_retired.lock() {
                    Ok(retired) => {
                        #[cfg(test)]
                        maintenance_diagnostic::emit(
                            self,
                            "provider_retirement_observed",
                            serde_json::json!({
                                "proof": match retired.as_ref() {
                                    Some(super::folder_stop_notification::WithdrawalOutcome::NotPublished) => "not_published",
                                    Some(super::folder_stop_notification::WithdrawalOutcome::Published { pending: None }) => "published_no_pending_notification",
                                    Some(super::folder_stop_notification::WithdrawalOutcome::Published { pending: Some(_) }) => "published_pending_notification",
                                    None => "absent",
                                },
                                "approved_committed": self.approved_committed.load(Ordering::Acquire)
                            }),
                        );
                        match retired.as_ref() {
                            Some(
                                super::folder_stop_notification::WithdrawalOutcome::Published {
                                    pending: Some(pending),
                                },
                            ) => {
                                // Only ProviderPlan's joined successful local cleanup
                                // can install this exact durable notification proof.
                                closure.deferred_notification = Some(pending.as_ref().clone());
                                closure.errors.push("Folder stopped locally; notification remains pending in the original registry".into());
                            }
                            Some(_) => closure.provider_outputs_settled = true,
                            None if !self.approved_committed.load(Ordering::Acquire) => {
                                closure.provider_outputs_settled = true
                            }
                            None => closure
                                .errors
                                .push("Original local retirement proof unavailable".into()),
                        }
                    }
                    Err(_) => closure
                        .errors
                        .push("Original local retirement proof unavailable".into()),
                }
            }
            if let Err(error) = result {
                if let Ok(mut first) = self.provider_first_error.lock() {
                    first.get_or_insert(error.clone());
                }
                closure.errors.push(error);
            } else if joined
                && closure.provider_outputs_settled
                && let Ok(mut plan) = self.provider_plan.lock()
            {
                *plan = None;
            }
        } else {
            #[cfg(test)]
            maintenance_diagnostic::emit(
                self,
                "provider_job_absent",
                serde_json::json!({
                    "provider_known": provider_known,
                    "approved_committed": self.approved_committed.load(Ordering::Acquire)
                }),
            );
            closure.provider_outputs_settled =
                provider_known && !self.approved_committed.load(Ordering::Acquire);
        }
        if let Ok(first) = self.provider_first_error.lock()
            && let Some(first) = first.as_ref()
            && !closure.errors.contains(first)
        {
            closure.errors.push(first.clone());
        }
        closure.local_upload_cleanup_complete = self.upload_store.lock().is_ok_and(|store| {
            store
                .as_ref()
                .is_none_or(|store| store.staging_retired() && !store.unacknowledged())
        });
        #[cfg(test)]
        maintenance_diagnostic::emit(
            self,
            "local_join_observed",
            serde_json::json!({
                "io_joined": closure.io_joined,
                "provider_outputs_settled": closure.provider_outputs_settled,
                "deferred_notification": closure.deferred_notification.is_some(),
                "local_upload_cleanup_complete": closure.local_upload_cleanup_complete,
                "can_release_current_owner": closure.can_release_current_owner(),
                "error_count": closure.errors.len()
            }),
        );
        closure
    }
}
#[derive(Default)]
pub(super) struct Registry {
    stopped: AtomicBool,
    owners: SyncMutex<BTreeMap<String, Arc<Owner>>>,
}
impl Registry {
    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(owners) = self.owners.lock() {
            for owner in owners.values() {
                owner.stop();
            }
        }
    }
    pub(super) async fn join(&self) -> Result<()> {
        self.stop();
        let owners = self
            .owners
            .lock()
            .map_err(|_| "Shared folder owners unavailable")?
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut unresolved = false;
        for owner in owners {
            let _close = owner.close_gate.lock().await;
            let closure = owner.join_io_locked().await;
            unresolved |= !closure.can_release_current_owner();
            if let Ok(mut view) = owner.projection.lock() {
                view.io_joined = closure.io_joined;
                view.provider_outputs_settled = closure.provider_outputs_settled;
                view.deferred_notification = closure.deferred_notification.clone();
                if let Some(error) = closure.errors.first() {
                    view.error = Some(error.clone());
                }
            }
            if closure.can_release_current_owner() {
                // Final runtime retirement releases only the exact fully joined
                // local owner. Its durable marker owns future notification work.
                // Removing this registry edge also breaks ProviderPlan's service
                // reference cycle; no active job or unretired staging is dropped.
                let mut current = self
                    .owners
                    .lock()
                    .map_err(|_| "Shared folder owners unavailable")?;
                if current
                    .get(&owner.approved.id)
                    .is_some_and(|value| Arc::ptr_eq(value, &owner))
                {
                    current.remove(&owner.approved.id);
                }
                if let Ok(mut plan) = owner.provider_plan.lock() {
                    *plan = None;
                }
            }
        }
        if unresolved {
            Err("Shared folder IO ownership remains unresolved".into())
        } else {
            Ok(())
        }
    }
}

/// Non-Clone token retaining the reviewed root, exact identity, and original Provider.
/// Dropping the token requests Stop; its registry still owns and joins opening IO.
pub struct Review {
    runtime: Option<ServiceRuntime>,
    service: CenteralService,
    owner: Arc<Owner>,
    previous: Option<ApprovedExport>,
    transferred: bool,
}
impl Drop for Review {
    fn drop(&mut self) {
        if !self.transferred {
            self.owner.stop();
        }
    }
}
pub struct Export {
    runtime: Option<ServiceRuntime>,
    service: CenteralService,
    owner: Arc<Owner>,
}
impl Drop for Export {
    fn drop(&mut self) {
        self.owner.stop();
    }
}
/// Cleanup alias only: it cannot approve roots or read files. Join observes the
/// same original owner even after a consuming Start returns an error.
#[derive(Clone)]
pub struct Stop {
    owner: Arc<Owner>,
}
impl Stop {
    pub fn request_stop(&self) {
        self.owner.stop();
    }
    pub fn projection(&self) -> Result<Projection> {
        let mut view = self.owner.projection()?;
        view.audience.policy_current = false;
        Ok(view)
    }
    pub async fn stop_and_join(&self) -> Closure {
        close(&self.owner).await
    }
}
impl Review {
    pub fn stop_handle(&self) -> Stop {
        Stop {
            owner: self.owner.clone(),
        }
    }
    pub fn failed_opening_cancellation(&self) -> Option<FailedOpeningCancellation> {
        if self.transferred
            || self.owner.approved_committed.load(Ordering::Acquire)
            || self.owner.starting.lock().ok()?.is_some()
        {
            return None;
        }
        let job = self.owner.opening.lock().ok()?.clone()?;
        let failed = job
            .result
            .lock()
            .ok()?
            .as_ref()
            .is_some_and(|(joined, result)| *joined && result.is_err());
        failed.then(|| FailedOpeningCancellation {
            owner: self.owner.clone(),
            job,
        })
    }
    pub fn provider_instance(&self) -> &str {
        &self.service.persistent_forward_instance
    }
    pub fn projection(&self) -> Result<Projection> {
        let mut view = self.owner.projection()?;
        if view.phase == Phase::Ready {
            let current = self
                .service
                .state
                .try_lock()
                .ok()
                .is_some_and(|state| confirm_audience(&state, &self.owner).is_ok());
            view.audience.policy_current = current;
        }
        Ok(view)
    }
    /// Preview is retained only in this actual opened-root owner. It changes no
    /// durable permissions until the user's consuming Start commits approval.
    pub async fn preview_policy(
        &mut self,
        policy: centeral_sdk::live_folder_policy::FolderPolicy,
    ) -> Result<centeral_sdk::live_folder_policy::FolderPolicyPreview> {
        self.ready().await?;
        let state = self.service.state.lock().await;
        confirm_audience(&state, &self.owner)?;
        let root = self
            .owner
            .policy_root
            .lock()
            .map_err(|_| "Folder policy root unavailable")?
            .clone();
        let preview = super::folder_read_policy::preview_owned(
            &state,
            &self.service.persistent_forward_instance,
            &self.owner.approved,
            root.as_deref(),
            policy,
        )?;
        let projected = super::folder_read_policy::prospective(
            &state,
            &self.service.persistent_forward_instance,
            &self.owner.approved,
            root.as_deref(),
            Some(&preview.update),
        )?;
        *self
            .owner
            .policy_intent
            .lock()
            .map_err(|_| "Folder policy review unavailable")? = Some(preview.update.clone());
        let mut view = self
            .owner
            .projection
            .lock()
            .map_err(|_| "Folder review unavailable")?;
        view.audience.policy = Some(projected);
        view.audience.policy_current = true;
        view.audience.policy_prospective = true;
        Ok(preview)
    }
    pub async fn clear_policy_preview(&mut self) -> Result<Projection> {
        self.ready().await?;
        let state = self.service.state.lock().await;
        super::folder_read_audience::confirm(&state, &self.owner.approved, &self.owner.audience)?;
        let root = self
            .owner
            .policy_root
            .lock()
            .map_err(|_| "Folder policy root unavailable")?
            .clone();
        let current = super::folder_read_policy::prospective(
            &state,
            &self.service.persistent_forward_instance,
            &self.owner.approved,
            root.as_deref(),
            None,
        )?;
        if self
            .owner
            .policy_initial
            .lock()
            .map_err(|_| "Folder initial policy unavailable")?
            .as_ref()
            != Some(&current)
        {
            return Err("Folder policy changed; review access again".into());
        }
        *self
            .owner
            .policy_intent
            .lock()
            .map_err(|_| "Folder policy review unavailable")? = None;
        let mut view = self
            .owner
            .projection
            .lock()
            .map_err(|_| "Folder review unavailable")?;
        view.audience.policy = Some(current);
        view.audience.policy_current = true;
        view.audience.policy_prospective = true;
        Ok(view.clone())
    }
    pub async fn ready(&self) -> Result<Projection> {
        let opening = self
            .owner
            .opening
            .lock()
            .map_err(|_| "Shared folder opening unavailable")?
            .clone()
            .ok_or("Shared folder opening unavailable")?;
        let (joined, result) = opening.join().await;
        if !joined {
            return Err("Shared folder opening remains owned".into());
        }
        result?;
        if self.owner.stop.load(Ordering::Acquire) {
            return Err("Shared folder review cancelled".into());
        }
        self.service
            .validate_folder_approval(&self.owner.approved)
            .await?;
        confirm_audience(&*self.service.state.lock().await, &self.owner)?;
        self.owner.projection()
    }
    pub async fn start(mut self) -> Result<Export> {
        self.start_retained().await
    }
    pub async fn start_retained(&mut self) -> Result<Export> {
        if self.transferred {
            return Err("Original shared folder review was already consumed".into());
        }
        self.ready().await?;
        let starting = {
            let sealed = self
                .owner
                .lifecycle
                .lock()
                .map_err(|_| "Shared folder admission unavailable")?;
            if *sealed || self.owner.stop.load(Ordering::Acquire) {
                return Err("Shared folder review cancelled".into());
            }
            let mut original_start = self
                .owner
                .starting
                .lock()
                .map_err(|_| "Shared folder Start ownership unavailable")?;
            let mut original_stop = self
                .owner
                .provider_stop
                .lock()
                .map_err(|_| "Shared folder Stop ownership unavailable")?;
            let mut original_plan = self
                .owner
                .provider_plan
                .lock()
                .map_err(|_| "Shared folder cleanup plan unavailable")?;
            if original_start.is_some() {
                return Err("Original shared folder Start is already owned".into());
            }
            let service = self.service.clone();
            let owner = self.owner.clone();
            let previous = self.previous.clone();
            let starting = Job::new(tokio::spawn(async move {
                if owner.stop.load(Ordering::Acquire) {
                    return Err("Shared folder review cancelled".into());
                }
                let policy_root = owner
                    .policy_root
                    .lock()
                    .map_err(|_| "Folder policy root unavailable")?
                    .clone();
                let intent = owner
                    .policy_intent
                    .lock()
                    .map_err(|_| "Folder policy review unavailable")?
                    .clone();
                let upload_intent = owner
                    .upload_intent
                    .lock()
                    .map_err(|_| "Upload review unavailable")?
                    .clone();
                if upload_intent.is_some() && upload_intent != intent {
                    return Err("Prepared additions policy changed; cancel this review".into());
                }
                if let Some(previous) = previous {
                    service
                        .replace_folder_export_with_policy(
                            &previous,
                            owner.approved.clone(),
                            policy_root,
                            intent,
                            |state| confirm_audience(state, &owner),
                        )
                        .await?;
                } else {
                    service
                        .approve_folder_export_with_policy(
                            owner.approved.clone(),
                            policy_root,
                            intent,
                            |state| confirm_audience(state, &owner),
                        )
                        .await?;
                }
                owner.approved_committed.store(true, Ordering::Release);
                if let Some(intent) = upload_intent {
                    let profile = owner
                        .upload_store
                        .lock()
                        .map_err(|_| "Upload storage unavailable")?
                        .as_ref()
                        .ok_or("Actual upload root is unavailable")?
                        .approval();
                    service
                        .arm_folder_uploads(&owner.approved, &intent, profile, &owner.signal)
                        .await?;
                }
                *owner
                    .previous_owner
                    .lock()
                    .map_err(|_| "Previous folder owner unavailable")? = None;
                let response = service
                    .handle(
                        &owner.approved.app,
                        Request::PollEvents {
                            after_sequence: 0,
                            limit: 512,
                        },
                    )
                    .await;
                let Response::Events(events) = response else {
                    return Err("Original folder event stream unavailable".into());
                };
                let cursor = events.last().map_or(0, |event| event.sequence);
                {
                    let sealed = owner
                        .lifecycle
                        .lock()
                        .map_err(|_| "Shared folder host admission unavailable")?;
                    let mut hosting = owner
                        .hosting
                        .lock()
                        .map_err(|_| "Shared folder host ownership unavailable")?;
                    if *sealed || owner.stop.load(Ordering::Acquire) || hosting.is_some() {
                        return Err("Shared folder Start was stopped".into());
                    }
                    let export = Export {
                        runtime: None,
                        service: service.clone(),
                        owner: owner.clone(),
                    };
                    *hosting = Some(Job::new(tokio::spawn(host::run(export, cursor))));
                }
                if !owner.stop.load(Ordering::Acquire) {
                    let publication = service.publish_local_folder_export(&owner.approved).await?;
                    owner
                        .projection
                        .lock()
                        .map_err(|_| "Shared folder review unavailable")?
                        .announcement_incomplete = !publication.notified;
                }
                Ok(())
            }));
            *original_start = Some(starting.clone());
            let plan = ProviderPlan {
                service: self.service.clone(),
                approved: self.owner.approved.clone(),
                retired: self.owner.provider_retired.clone(),
            };
            *original_plan = Some(plan.clone());
            let start = starting.clone();
            let owner = self.owner.clone();
            let mut stopped = owner.signal.subscribe();
            *original_stop = Some(Job::new(tokio::spawn(async move {
                cancelled(&mut stopped).await;
                let (joined, _) = start.join().await;
                if !joined {
                    return Err("Original shared folder Start ownership remains unresolved".into());
                }
                if owner.approved_committed.load(Ordering::Acquire) {
                    plan.cleanup().await
                } else {
                    Ok(())
                }
            })));
            starting
        };
        // Cancellation drops only this waiter. The registry owns the exact Start,
        // publication and Stop jobs before the first mutating await is polled.
        let (joined, result) = starting.join().await;
        if !joined {
            return Err("Original shared folder Start ownership remains unresolved".into());
        }
        result?;
        let state = self.service.state.lock().await;
        self.service.folder_reads.with_active_admission(|| {
            // Notification awaits can outlive a resource/Provider retirement.
            // Hand back only the same still-admitted local host.
            self.service
                .validate_folder_publication(&state, &self.owner.approved, true)?;
            let mut view = self
                .owner
                .projection
                .lock()
                .map_err(|_| "Shared folder review unavailable")?;
            if self.owner.stop.load(Ordering::Acquire) {
                return Err("Shared folder review cancelled".into());
            }
            view.phase = Phase::Sharing;
            self.transferred = true;
            Ok(())
        })?;
        drop(state);
        Ok(Export {
            runtime: self.runtime.clone(),
            service: self.service.clone(),
            owner: self.owner.clone(),
        })
    }
    pub async fn close(&self) -> Closure {
        close(&self.owner).await
    }
    pub fn recover_stopped_export(&mut self) -> Result<Option<Export>> {
        if self.transferred {
            return Err("Original shared folder review was already consumed".into());
        }
        let view = self.owner.projection()?;
        let uploads_retired = self.owner.upload_store.lock().is_ok_and(|store| {
            store
                .as_ref()
                .is_none_or(|store| store.staging_retired() && !store.unacknowledged())
        });
        if view.phase != Phase::Stopped
            || !view.io_joined
            || !uploads_retired
            || (!view.provider_outputs_settled && view.deferred_notification.is_none())
        {
            return Err("Original shared folder cleanup remains incomplete".into());
        }
        if !self.owner.approved_committed.load(Ordering::Acquire) {
            return Ok(None);
        }
        let owners = self
            .service
            .folder_linux
            .owners
            .lock()
            .map_err(|_| "Original shared folder owner unavailable")?;
        if owners
            .get(&self.owner.approved.id)
            .is_none_or(|owner| !Arc::ptr_eq(owner, &self.owner))
        {
            return Err("Original shared folder owner was replaced".into());
        }
        self.transferred = true;
        Ok(Some(Export {
            runtime: self.runtime.clone(),
            service: self.service.clone(),
            owner: self.owner.clone(),
        }))
    }
}
impl Export {
    pub fn stop_handle(&self) -> Stop {
        Stop {
            owner: self.owner.clone(),
        }
    }
    pub fn provider_instance(&self) -> &str {
        &self.service.persistent_forward_instance
    }
    pub async fn projection(&self) -> Result<Projection> {
        let state = self.service.state.lock().await;
        if state.local_public_key != self.owner.approved.account
            || state.current_device_id != self.owner.approved.device
        {
            return Err("Original folder account changed".into());
        }
        let mut view = self.owner.projection()?;
        let mut current = audience(&state, &self.owner.approved);
        current.policy = Some(
            self.service
                .folder_policy_projection(&state, &self.owner.approved)?,
        );
        current.policy_current = true;
        current.policy_prospective = false;
        view.audience = current;
        Ok(view)
    }
    pub fn request_stop(&self) {
        self.owner.stop();
    }
    pub async fn stop_and_join(&self) -> Closure {
        close(&self.owner).await
    }
    /// Called only for payloads delivered by the original authenticated hosted
    /// session. Decoder/cursor ownership belongs to that session's retained pump.
    pub async fn dispatch(
        &self,
        session: &str,
        message: centeral_sdk::live_folder_request::FolderMessage,
    ) -> Result<()> {
        self.dispatch_inner(session, message, None).await
    }
    async fn dispatch_hosted(
        &self,
        session: &str,
        message: centeral_sdk::live_folder_request::FolderMessage,
        host: &host::SessionRetirement,
    ) -> Result<()> {
        self.dispatch_inner(session, message, Some(host)).await
    }
    async fn dispatch_inner(
        &self,
        session: &str,
        message: centeral_sdk::live_folder_request::FolderMessage,
        host: Option<&host::SessionRetirement>,
    ) -> Result<()> {
        use centeral_sdk::live_folder_request::{FolderMessage, RequestOperation};
        message
            .validate()
            .map_err(|_| "Invalid shared folder request")?;
        match message {
            FolderMessage::Request { request } => {
                if request.export_id != self.owner.approved.id
                    || request.export_revision != self.owner.approved.revision
                {
                    return Err("Shared folder approval changed".into());
                }
                if request.acknowledged_through > 0 {
                    self.acknowledge(session, request.acknowledged_through)
                        .await?;
                }
                let operation = request
                    .operation
                    .provider_operation()
                    .map_err(|_| "Invalid shared folder operation")?;
                let response = self
                    .service
                    .begin_folder_read(
                        &self.owner.approved.app,
                        self.owner.approved.id.clone(),
                        self.owner.approved.revision,
                        session.into(),
                        request.request_id,
                        operation,
                    )
                    .await;
                let ticket = match response {
                    Response::FolderRead(ticket) => ticket,
                    _ => {
                        if let RequestOperation::CloseCopy { token } = request.operation {
                            self.cleanup_copy(session, &token).await?;
                            return Err(
                                "Copy closed locally; reply permission is unavailable".into()
                            );
                        }
                        return Err("Shared folder read is unavailable".into());
                    }
                };
                self.serve(&ticket.id).await?;
                self.join_read(&ticket.id).await
            }
            FolderMessage::Close { close } => {
                if close.export_id != self.owner.approved.id
                    || close.export_revision != self.owner.approved.revision
                {
                    return Err("Shared folder approval changed".into());
                }
                if close.acknowledged_through > 0 {
                    self.acknowledge(session, close.acknowledged_through)
                        .await?;
                }
                self.service
                    .close_folder_adapter_session(&self.owner.approved, session)
                    .await?;
                self.release_closed_session(session, host).await
            }
        }
    }
    async fn release_closed_session(
        &self,
        session: &str,
        host: Option<&host::SessionRetirement>,
    ) -> Result<()> {
        let reads = self
            .owner
            .reads
            .lock()
            .map_err(|_| "Shared folder reads unavailable")?
            .values()
            .filter(|read| read.ticket.session_id == session)
            .cloned()
            .collect::<Vec<_>>();
        for read in reads {
            read.stop.store(true, Ordering::Release);
            if !read.job.join().await.0 {
                return Err("Original shared folder IO remains owned".into());
            }
        }
        #[cfg(test)]
        {
            // A fixture can pause only this exact original Owner/session. No
            // Owner lock crosses the await. Sender loss resumes the real path;
            // it neither supplies a result nor changes Stop/admission semantics.
            let gate = {
                let mut slot = self
                    .owner
                    .host_cleanup_test_gate
                    .lock()
                    .expect("owned host cleanup gate");
                if slot.as_ref().is_some_and(|gate| gate.session == session) {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.released.await;
            }
        }
        let key = format!("session-{session}");
        let job = if let Some(host) = host {
            self.owner.host_session_retirement(host, session)?
        } else {
            self.owner.maintenance_job(&key, || {
                let owner = self.owner.clone();
                let root = owner.root.clone();
                let session = session.to_owned();
                Job::new(tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let mut root = root
                            .lock()
                            .map_err(|_| "Shared folder root unavailable".to_owned())?;
                        if let Some(root) = root.as_mut() {
                            root.forget_session(&session);
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|_| "Shared folder cleanup worker failed".to_owned())
                    .and_then(|value| value);
                    if let Ok(mut admission) = owner.admission.lock() {
                        *admission = false;
                    }
                    result
                }))
            })?
        };
        #[cfg(test)]
        if host.is_some()
            && let Ok(mut observation) = self.owner.host_session_retirement_observation.lock()
            && let Some(observation) = observation.take_if(|value| value.session == session)
        {
            let _ = observation.admitted.send(job.clone());
        }
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Shared folder cleanup ownership remains unresolved".into());
        }
        if result.is_ok() {
            self.owner
                .maintenance
                .lock()
                .map_err(|_| "Shared folder cleanup unavailable")?
                .remove(&key);
        }
        result
    }
    /// Cleanup needs original capability identity, not fresh read permission.
    /// No reply is emitted here; the caller must preserve unobserved remote ACK.
    pub(crate) async fn cleanup_copy(&self, session: &str, token: &str) -> Result<()> {
        self.service
            .validate_folder_cleanup_session(&self.owner.approved, session)
            .await?;
        wire::validate_id(token).map_err(|_| "Invalid copy token")?;
        let key = format!("copy-{token}");
        let job = self.owner.maintenance_job(&key, || {
            let owner = self.owner.clone();
            let root = owner.root.clone();
            let stopped = owner.stop.clone();
            let operation = FolderReadOperation::CloseCopy {
                token: token.into(),
            };
            let session = session.to_owned();
            Job::new(tokio::spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    root.lock()
                        .map_err(|_| "Shared folder root unavailable")?
                        .as_mut()
                        .ok_or("Shared folder root unavailable")?
                        .read(&session, &operation, &stopped, &AtomicBool::new(false))
                        .map(|_| ())
                        .map_err(|_| "Original copy cleanup was not observed".to_owned())
                })
                .await
                .map_err(|_| "Shared folder cleanup worker failed".to_owned())
                .and_then(|value| value);
                if let Ok(mut admission) = owner.admission.lock() {
                    *admission = false;
                }
                result
            }))
        })?;
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Shared folder cleanup ownership remains unresolved".into());
        }
        if result.is_ok() {
            self.owner
                .maintenance
                .lock()
                .map_err(|_| "Shared folder cleanup unavailable")?
                .remove(&key);
        }
        result
    }
    pub(crate) async fn serve(&self, ticket_id: &str) -> Result<()> {
        if self.owner.stop.load(Ordering::Acquire) {
            return Err("Shared folder stopped".into());
        }
        let (ticket, cancellation) = self
            .service
            .validate_folder_adapter_ticket(&self.owner.approved, ticket_id)
            .await?;
        let sealed = self
            .owner
            .lifecycle
            .lock()
            .map_err(|_| "Shared folder admission unavailable")?;
        let mut admission = self
            .owner
            .admission
            .lock()
            .map_err(|_| "Shared folder admission unavailable")?;
        let mut reads = self
            .owner
            .reads
            .lock()
            .map_err(|_| "Shared folder reads unavailable")?;
        if *sealed
            || self.owner.stop.load(Ordering::Acquire)
            || *admission
            || reads.contains_key(ticket_id)
            || reads.len() >= wire::MAX_TICKETS
        {
            return Err("Shared folder read is already owned or requires acknowledgement".into());
        }
        *admission = true;
        let stop = Arc::new(AtomicBool::new(false));
        let service = self.service.clone();
        let owner = self.owner.clone();
        let original = ticket.clone();
        let operation_stop = stop.clone();
        let job = Job::new(tokio::spawn(async move {
            let result =
                serve_original(&service, &owner, &original, cancellation, operation_stop).await;
            if let Ok(mut admission) = owner.admission.lock() {
                *admission = false;
            }
            result
        }));
        reads.insert(ticket_id.into(), Arc::new(ReadJob { ticket, stop, job }));
        Ok(())
    }
    pub(crate) async fn join_read(&self, ticket_id: &str) -> Result<()> {
        let read = self
            .owner
            .reads
            .lock()
            .map_err(|_| "Shared folder reads unavailable")?
            .get(ticket_id)
            .cloned()
            .ok_or("Original folder read unavailable")?;
        let (joined, result) = read.job.join().await;
        if !joined {
            return Err("Shared folder IO ownership remains unresolved".into());
        }
        result
    }
    /// Caller explicitly acknowledges consumed results. Never evict an unknown
    /// read merely to make room; its real worker must have joined first.
    pub(crate) async fn acknowledge(&self, session: &str, through: u64) -> Result<()> {
        let reads = self
            .owner
            .reads
            .lock()
            .map_err(|_| "Shared folder reads unavailable")?
            .values()
            .filter(|read| read.ticket.session_id == session && read.ticket.request_id <= through)
            .cloned()
            .collect::<Vec<_>>();
        for read in reads {
            let (joined, _) = read.job.join().await;
            if !joined {
                return Err("Shared folder IO ownership remains unresolved".into());
            }
        }
        if !matches!(
            self.service
                .retire_folder_reads(
                    &self.owner.approved.app,
                    &self.owner.approved.id,
                    self.owner.approved.revision,
                    session,
                    through
                )
                .await,
            Response::FolderReadsRetired(_)
        ) {
            return Err("Shared folder receipt acknowledgement remains pending".into());
        }
        self.owner
            .reads
            .lock()
            .map_err(|_| "Shared folder reads unavailable")?
            .retain(|_, read| {
                read.ticket.session_id != session || read.ticket.request_id > through
            });
        Ok(())
    }
    /// A separate explicit action acknowledges this stopped epoch and selects a
    /// new root. The slot ID stays fixed; no old revision or session ID is reborn.
    pub async fn review_again(&mut self, selected_path: PathBuf) -> Result<Review> {
        let closure = self.stop_and_join().await;
        if !closure.is_closed() {
            return Err("Shared folder closure remains incomplete".into());
        }
        if self
            .owner
            .upload_store
            .lock()
            .map_err(|_| "Upload recovery unavailable")?
            .as_ref()
            .is_some_and(|store| store.unacknowledged())
        {
            return Err("Acknowledge settled original uploads or retain unresolved recovery before replacing this root".into());
        }
        self.service
            .acknowledge_folder_export_epoch(&self.owner.approved)
            .await?;
        let mut review = self
            .service
            .review_linux_folder_inner(
                self.owner.approved.app.clone(),
                self.owner.approved.resource.clone(),
                self.owner.approved.public_key.clone(),
                selected_path,
                Some(self.owner.clone()),
            )
            .await?;
        review.runtime = self.runtime.clone();
        Ok(review)
    }
}
async fn close(owner: &Owner) -> Closure {
    owner.stop();
    let _close = owner.close_gate.lock().await;
    let mut closure = owner.join_io_locked().await;
    let upload_debt = match owner.upload_store.lock() {
        Ok(value) => value.as_ref().is_some_and(|store| store.unacknowledged()),
        Err(_) => true,
    };
    if closure.can_release_current_owner()
        && !upload_debt
        && !owner.approved_committed.load(Ordering::Acquire)
    {
        let released = (|| -> Result<()> {
            let registry = owner
                .registry
                .upgrade()
                .ok_or("Original folder registry unavailable")?;
            let mut owners = registry
                .owners
                .lock()
                .map_err(|_| "Original folder registry unavailable")?;
            let mut previous = owner
                .previous_owner
                .lock()
                .map_err(|_| "Previous folder owner unavailable")?;
            if owners
                .get(&owner.approved.id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), owner))
            {
                if let Some(previous) = previous.take() {
                    owners.insert(owner.approved.id.clone(), previous);
                } else if owner.first_review {
                    owners.remove(&owner.approved.id);
                } else {
                    return Err("Original replacement review predecessor unavailable".into());
                }
            }
            Ok(())
        })();
        if let Err(error) = released {
            closure.io_joined = false;
            closure.errors.push(error);
        }
    }
    if let Ok(mut view) = owner.projection.lock() {
        view.io_joined = closure.io_joined;
        view.provider_outputs_settled = closure.provider_outputs_settled;
        view.deferred_notification = closure.deferred_notification.clone();
        view.phase = if closure.can_finish_local_cleanup() {
            Phase::Stopped
        } else {
            Phase::Stopping
        };
        view.error = closure.errors.first().cloned();
    }
    closure
}
async fn serve_original(
    service: &CenteralService,
    owner: &Arc<Owner>,
    ticket: &FolderReadTicket,
    mut cancellation: watch::Receiver<bool>,
    operation_stop: Arc<AtomicBool>,
) -> Result<()> {
    // Revalidate immediately before this separately scheduled blocking job.
    service
        .claim_folder_adapter_ticket(&owner.approved, &ticket.id)
        .await?;
    if owner.stop.load(Ordering::Acquire) || *cancellation.borrow() {
        return Err("Shared folder read cancelled".into());
    }
    let root = owner.root.clone();
    let stopped = owner.stop.clone();
    let worker_stop = operation_stop.clone();
    let operation = ticket.operation.clone();
    let session = ticket.session_id.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        root.lock()
            .map_err(|_| io::ReadError::Unavailable)?
            .as_mut()
            .ok_or(io::ReadError::Unavailable)?
            .read(&session, &operation, &stopped, &worker_stop)
    });
    let mut root_stop = owner.signal.subscribe();
    let batch = tokio::select! {
        biased;
        _ = cancelled(&mut cancellation) => { operation_stop.store(true, Ordering::Release); worker.await },
        _ = cancelled(&mut root_stop) => { operation_stop.store(true, Ordering::Release); worker.await },
        result = &mut worker => result,
    }.map_err(|_| "Shared folder blocking worker failed")?;
    let outputs = match batch {
        Ok(batch) => batch.outputs,
        Err(error) => {
            let code = match error {
                io::ReadError::Cancelled => FolderReadFailure::Cancelled,
                io::ReadError::Changed => FolderReadFailure::Changed,
                io::ReadError::Unavailable => FolderReadFailure::Unavailable,
                io::ReadError::Unsupported => FolderReadFailure::Unsupported,
                io::ReadError::Io => FolderReadFailure::Io,
            };
            if let Ok(mut view) = owner.projection.lock() {
                view.issue = Some(code);
            }
            vec![FolderReadResult::Failed { code }]
        }
    };
    for (index, output) in outputs.into_iter().enumerate() {
        if owner.stop.load(Ordering::Acquire) {
            return Err("Shared folder stopped".into());
        }
        let sequence = u64::try_from(index)
            .map_err(|_| "Shared folder output index invalid")?
            .checked_add(1)
            .ok_or("Shared folder output index exhausted")?;
        let response = service
            .folder_read_output(&owner.approved.app, ticket.id.clone(), sequence, output)
            .await;
        if !matches!(response, Response::FolderRead(_)) {
            return Err("Shared folder output authority or transport changed".into());
        }
        // Actual original retained sender, not a timed sleep/status assumption.
        service
            .join_folder_read_output(&owner.approved.app, &ticket.id)
            .await?;
    }
    Ok(())
}
async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() || receiver.changed().await.is_err() {
            return;
        }
    }
}
#[cfg(test)]
pub(super) fn observe_host_session_retirement(
    export: &Export,
    session: &str,
) -> Result<HostSessionRetirementObserver> {
    let mut observation = export
        .owner
        .host_session_retirement_observation
        .lock()
        .map_err(|_| "Hosted session cleanup observation unavailable")?;
    if observation.is_some() {
        return Err("Hosted session cleanup observation is already armed".into());
    }
    let (admitted, receiver) = tokio::sync::oneshot::channel();
    *observation = Some(HostSessionRetirementObservation {
        session: session.into(),
        admitted,
    });
    Ok(HostSessionRetirementObserver { admitted: receiver })
}

#[cfg(test)]
pub(super) async fn verify_maintenance_stop(export: &Export) -> Result<Closure> {
    use std::{future::Future, task::Poll};
    let (release, released) = std::sync::mpsc::channel();
    let (started, entered) = tokio::sync::oneshot::channel();
    let owner = export.owner.clone();
    let job = export
        .owner
        .maintenance_job("owned-fixture-maintenance", || {
            Job::new(tokio::spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    released
                        .recv()
                        .map_err(|_| "Fixture maintenance release unavailable".to_owned())
                })
                .await
                .map_err(|_| "Fixture maintenance worker failed".to_owned())
                .and_then(|value| value);
                if let Ok(mut admission) = owner.admission.lock() {
                    *admission = false;
                }
                result
            }))
        })?;
    let entered = entered.await.is_ok();
    let closing = export.stop_and_join();
    tokio::pin!(closing);
    let early = std::future::poll_fn(|cx| {
        Poll::Ready(match closing.as_mut().poll(cx) {
            Poll::Ready(value) => Some(value),
            Poll::Pending => None,
        })
    })
    .await;
    let pending = early.is_none();
    let dispatched = AtomicBool::new(false);
    let rejected = export
        .owner
        .maintenance_job("late-fixture-maintenance", || {
            dispatched.store(true, Ordering::Release);
            Job::new(tokio::spawn(async { Ok(()) }))
        })
        .is_err();
    let released = release.send(()).is_ok();
    let closure = match early {
        Some(value) => value,
        None => closing.await,
    };
    let joined = job.join().await;
    let post_close_rejected = export
        .owner
        .maintenance_job("after-joined-fixture-maintenance", || {
            dispatched.store(true, Ordering::Release);
            Job::new(tokio::spawn(async { Ok(()) }))
        })
        .is_err();
    if !entered
        || !pending
        || !rejected
        || !post_close_rejected
        || dispatched.load(Ordering::Acquire)
        || !released
        || !joined.0
        || joined.1.is_err()
    {
        return Err("Actual maintenance job was not retained across Stop admission sealing".into());
    }
    Ok(closure)
}

#[cfg(test)]
#[tokio::test]
async fn failed_review_cancellation_preserves_cleanup_error_provenance() {
    use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
    const APP: &str = "owned.failed-review";
    fn check(value: bool, message: &str) -> Result<()> {
        if value { Ok(()) } else { Err(message.into()) }
    }
    let temporary = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temporary.path().join("provider")).unwrap();
    let result: Result<()> = async {
        check(
            !matches!(
                service
                    .handle(
                        APP,
                        Request::RegisterApp(AppRegistration {
                            display_name: "Owned failed review".into(),
                            protocols: vec![wire::PROTOCOL.into()],
                        })
                    )
                    .await,
                Response::Error { .. }
            ),
            "fixture app registration failed",
        )?;
        let Response::Resource(resource) = service
            .handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: "folder".into(),
                    display_name: "Owned folder".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                }),
            )
            .await
        else {
            return Err("fixture resource registration failed".into());
        };
        let mut observed_opening_error = None;
        for cleanup_failure in [false, true] {
            let review = service
                .review_linux_folder(
                    APP.into(),
                    resource.key.clone(),
                    resource.public_key.clone(),
                    temporary.path().join("absent-selected-root"),
                )
                .await?;
            check(
                review.ready().await.is_err(),
                "missing root unexpectedly opened",
            )?;
            let original_error = review
                .projection()?
                .error
                .ok_or("failed opening diagnostic missing")?;
            observed_opening_error = Some(original_error.clone());
            let acknowledgement = review
                .failed_opening_cancellation()
                .ok_or("normal failed opening proof absent")?;
            if cleanup_failure {
                // A distinct, actually joined cleanup job returns the same text.
                // Its error must survive; error-string matching is insufficient.
                let owner = review.owner.clone();
                let error = original_error.clone();
                review.owner.maintenance_job("owned-cleanup-failure", || {
                    Job::new(tokio::spawn(async move {
                        if let Ok(mut admission) = owner.admission.lock() {
                            *admission = false;
                        }
                        Err(error)
                    }))
                })?;
            }
            let mut closure = review.stop_handle().stop_and_join().await;
            check(
                closure.can_release_current_owner(),
                "original local owners did not join",
            )?;
            check(
                closure.errors.len() == if cleanup_failure { 2 } else { 1 },
                "ordinary close lost opening/cleanup diagnostic provenance",
            )?;
            let mut unsettled = closure.clone();
            unsettled.io_joined = false;
            check(
                review
                    .failed_opening_cancellation()
                    .ok_or("original proof absent")?
                    .acknowledge(&mut unsettled)
                    .is_none()
                    && unsettled.errors == closure.errors,
                "acknowledgement excused unresolved IO",
            )?;
            check(
                acknowledgement.acknowledge(&mut closure) == Some(original_error.clone()),
                "explicit cancellation did not identify the original opening failure",
            )?;
            check(
                closure.errors
                    == if cleanup_failure {
                        vec![original_error]
                    } else {
                        Vec::new()
                    },
                "acknowledging the opening failure also hid a separate cleanup failure",
            )?;
            drop(review);
        }
        let folder = temporary.path().join("present-root");
        std::fs::create_dir(&folder).map_err(|error| error.to_string())?;
        let review = service
            .review_linux_folder(APP.into(), resource.key, resource.public_key, folder)
            .await?;
        review.ready().await?;
        check(
            review.failed_opening_cancellation().is_none(),
            "successful opening acquired failure acknowledgement",
        )?;
        let expected_error = observed_opening_error.ok_or("original opening diagnostic absent")?;
        let cleanup_error = expected_error.clone();
        let owner = review.owner.clone();
        review
            .owner
            .maintenance_job("owned-later-unavailable", || {
                Job::new(tokio::spawn(async move {
                    if let Ok(mut admission) = owner.admission.lock() {
                        *admission = false;
                    }
                    Err(cleanup_error)
                }))
            })?;
        let closure = review.close().await;
        check(
            closure.can_release_current_owner() && closure.errors == vec![expected_error],
            "later cleanup unavailability was mistaken for acknowledged opening history",
        )?;
        check(
            review.failed_opening_cancellation().is_none(),
            "cleanup failure acquired opening proof",
        )?;
        Ok(())
    }
    .await;
    let joined = service.folder_linux.join().await;
    let storage = service.backends.shutdown().await;
    result.unwrap();
    joined.unwrap();
    storage.unwrap();
}
impl CenteralService {
    pub(crate) async fn review_linux_folder(
        &self,
        app: String,
        resource: ResourceKey,
        public_key: String,
        selected_path: PathBuf,
    ) -> Result<Review> {
        self.review_linux_folder_inner(app, resource, public_key, selected_path, None)
            .await
    }
    async fn review_linux_folder_inner(
        &self,
        app: String,
        resource: ResourceKey,
        public_key: String,
        selected_path: PathBuf,
        previous: Option<Arc<Owner>>,
    ) -> Result<Review> {
        let (approved, reviewed_audience) = {
            let state = self.state.lock().await;
            if previous.as_ref().is_some_and(|owner| {
                owner.approved.account != state.local_public_key || owner.approved.app != app
            }) {
                return Err("Shared folder original owner changed".into());
            }
            let (id, revision) = match &previous {
                Some(owner) => (
                    owner.approved.id.clone(),
                    owner
                        .approved
                        .revision
                        .checked_add(1)
                        .ok_or("Shared folder revision exhausted")?,
                ),
                None => match super::folder_read_advertisement::folder_export_descriptor(
                    &state,
                    &resource,
                    &public_key,
                    &state.current_device_id,
                )? {
                    Some(descriptor) => (
                        descriptor.export_id,
                        descriptor
                            .export_revision
                            .checked_add(1)
                            .ok_or("Shared folder publication revision exhausted")?,
                    ),
                    None => (hex::encode(rand::random::<[u8; 16]>()), 1),
                },
            };
            let approved = ApprovedExport {
                id,
                revision,
                account: state.local_public_key.clone(),
                device: state.current_device_id.clone(),
                app,
                resource,
                public_key,
                root_identity: hex::encode(rand::random::<[u8; 16]>()),
            };
            let reviewed = audience(&state, &approved);
            (approved, reviewed)
        };
        self.validate_folder_approval(&approved).await?;
        let (signal, _) = watch::channel(false);
        let owner = Arc::new(Owner {
            #[cfg(test)]
            diagnostic_owner: maintenance_diagnostic::next_owner(),
            #[cfg(test)]
            host_cleanup_test_gate: SyncMutex::new(None),
            #[cfg(test)]
            host_session_retirement_observation: SyncMutex::new(None),
            approved: approved.clone(),
            audience: reviewed_audience.clone(),
            provider_instance: self.persistent_forward_instance.clone(),
            policy_root: SyncMutex::new(None),
            policy_initial: SyncMutex::new(None),
            policy_intent: SyncMutex::new(None),
            registry: Arc::downgrade(&self.folder_linux),
            first_review: previous.is_none(),
            previous_owner: SyncMutex::new(previous.clone()),
            stop: Arc::new(AtomicBool::new(false)),
            signal,
            root: Arc::new(SyncMutex::new(None)),
            projection: SyncMutex::new(Projection {
                context: Context::from(&approved),
                audience: reviewed_audience,
                phase: Phase::Opening,
                selected_path: selected_path.clone(),
                device: None,
                inode: None,
                io_joined: false,
                provider_outputs_settled: false,
                announcement_incomplete: false,
                deferred_notification: None,
                error: None,
                issue: None,
            }),
            opening: SyncMutex::new(None),
            starting: SyncMutex::new(None),
            hosting: SyncMutex::new(None),
            approved_committed: AtomicBool::new(false),
            provider_stop: SyncMutex::new(None),
            provider_plan: SyncMutex::new(None),
            provider_retired: Arc::new(SyncMutex::new(None)),
            provider_first_error: SyncMutex::new(None),
            reads: SyncMutex::new(BTreeMap::new()),
            maintenance: SyncMutex::new(BTreeMap::new()),
            upload_preparing: SyncMutex::new(None),
            upload_intent: SyncMutex::new(None),
            upload_store: Arc::new(SyncMutex::new(None)),
            upload_jobs: SyncMutex::new(BTreeMap::new()),
            upload_requests: SyncMutex::new(BTreeMap::new()),
            upload_cleanup: SyncMutex::new(None),
            upload_ack: SyncMutex::new(None),
            upload_first_error: SyncMutex::new(None),
            admission: SyncMutex::new(false),
            lifecycle: SyncMutex::new(false),
            close_gate: Mutex::new(()),
        });
        let mut owners = self
            .folder_linux
            .owners
            .lock()
            .map_err(|_| "Shared folder owners unavailable")?;
        if previous.is_none()
            && owners.values().any(|owner| {
                owner.approved.account == approved.account
                    && owner.approved.device == approved.device
                    && owner.approved.resource == approved.resource
            })
        {
            return Err("This resource already has an owned shared folder review or export".into());
        }
        if self.folder_linux.stopped.load(Ordering::Acquire)
            || (previous.is_none() && owners.len() >= wire::MAX_EXPORTS)
            || previous.as_ref().is_some_and(|old| {
                owners
                    .get(&old.approved.id)
                    .is_none_or(|current| !Arc::ptr_eq(current, old))
            })
        {
            return Err("Shared folder review capacity reached".into());
        }
        let original = owner.clone();
        let worker_stop = owner.stop.clone();
        let policy_service = self.clone();
        let job = Job::new(tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || io::Root::open(&selected_path, &worker_stop))
                    .await
                    .map_err(|_| "Shared folder opening worker failed")?;
            match result {
                Ok(root) => {
                    let summary = root.summary();
                    let state = policy_service.state.lock().await;
                    super::folder_read_audience::confirm(
                        &state,
                        &original.approved,
                        &original.audience,
                    )?;
                    let policy = super::folder_read_policy::prospective(
                        &state,
                        &policy_service.persistent_forward_instance,
                        &original.approved,
                        summary.policy_identity.as_deref(),
                        None,
                    )?;
                    let mut current_audience = audience(&state, &original.approved);
                    current_audience.policy = Some(policy.clone());
                    current_audience.policy_current = true;
                    current_audience.policy_prospective = true;
                    drop(state);
                    *original
                        .policy_root
                        .lock()
                        .map_err(|_| "Folder policy root unavailable")? =
                        summary.policy_identity.clone();
                    *original
                        .policy_initial
                        .lock()
                        .map_err(|_| "Folder initial policy unavailable")? = Some(policy);
                    *original
                        .root
                        .lock()
                        .map_err(|_| "Shared folder root unavailable")? = Some(root);
                    let mut view = original
                        .projection
                        .lock()
                        .map_err(|_| "Shared folder state unavailable")?;
                    view.audience = current_audience;
                    view.device = Some(summary.device);
                    view.inode = Some(summary.inode);
                    view.phase = if original.stop.load(Ordering::Acquire) {
                        Phase::Stopping
                    } else {
                        Phase::Ready
                    };
                    Ok(())
                }
                Err(error) => {
                    if let Ok(mut view) = original.projection.lock() {
                        view.phase = Phase::Failed;
                        view.error = Some(error.clone());
                    }
                    Err(error)
                }
            }
        }));
        *owner
            .opening
            .lock()
            .map_err(|_| "Shared folder opening unavailable")? = Some(job);
        owners.insert(approved.id.clone(), owner.clone());
        #[cfg(test)]
        maintenance_diagnostic::emit(&owner, "owner_registered", serde_json::json!({}));
        Ok(Review {
            runtime: None,
            service: self.clone(),
            owner,
            previous: previous.map(|value| value.approved.clone()),
            transferred: false,
        })
    }
}

impl ServiceRuntime {
    /// Read-only recovery visibility for the original account and app. This
    /// neither creates an owner nor attempts network delivery.
    pub async fn pending_linux_folder_notifications(
        &self,
        app: &str,
    ) -> Result<Vec<super::folder_stop_notification::PendingWithdrawal>> {
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("Original folder service unavailable")?;
        service.pending_folder_withdrawals(app).await
    }

    /// Trusted shell entry after ordinary folder selection. The root is opened
    /// and reviewed before a separate consuming Start call can publish access.
    pub async fn review_linux_folder(
        &self,
        app: String,
        resource: ResourceKey,
        public_key: String,
        selected_path: PathBuf,
    ) -> Result<Review> {
        if self.retirement.status() != RetirementStatus::Active {
            return Err("Original Provider is retiring".into());
        }
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("Original folder service unavailable")?;
        let mut review = service
            .review_linux_folder(app, resource, public_key, selected_path)
            .await?;
        review.runtime = Some(self.clone());
        if self.retirement.status() != RetirementStatus::Active {
            return Err("Original Provider retired during review".into());
        }
        Ok(review)
    }
}

#[cfg(test)]
mod host_cleanup_stop_race {
    use super::*;
    use crate::service::loopback_goodput::OwnedGoodputPair;
    use centeral_sdk::live_folder_policy::{
        FolderGrant, FolderPolicy, FolderPrincipal, FolderRights,
    };
    use centeral_sdk::live_folder_request::{FolderRequester, RequestContext, RequestOperation};
    use centeral_sdk::protocol::SessionOperationId;
    use futures::FutureExt as _;
    use std::{future::Future, panic::AssertUnwindSafe, task::Poll, time::Duration};

    const APP: &str = "owned.host-cleanup-stop";
    fn sdk<T>(value: centeral_sdk::Result<T>) -> Result<T> {
        value.map_err(|error| error.to_string())
    }
    fn check(value: bool, message: &str) -> Result<()> {
        if value { Ok(()) } else { Err(message.into()) }
    }
    struct Prepared {
        export: Export,
        requester: FolderRequester,
        session: String,
        hosting: Arc<Job>,
        provider: Arc<Job>,
        entered: tokio::sync::oneshot::Receiver<()>,
        release: tokio::sync::oneshot::Sender<()>,
    }
    async fn prepare(pair: &mut OwnedGoodputPair) -> Result<Prepared> {
        pair.setup().await?;
        let local = pair.side(0)?;
        let remote = pair.side(1)?;
        let host = pair.client(0, APP).await?;
        let visitor = pair.client(1, APP).await?;
        let service = pair.service(0)?;
        sdk(host
            .register_app("Owned cleanup race", vec![wire::PROTOCOL.into()])
            .await)?;
        sdk(visitor
            .register_app("Owned cleanup race", vec![wire::PROTOCOL.into()])
            .await)?;
        let resource = sdk(host
            .register_resource(
                "folder",
                "Owned folder",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await)?;
        let group = sdk(host.create_group("Owned readers").await)?;
        sdk(host
            .add_group_member(&group.id, &remote.account_id, GroupRole::Spectator)
            .await)?;
        sdk(host.share_resource(&group.id, "folder").await)?;
        let directory = pair.root().join("owned-host-cleanup-root");
        std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
        std::fs::write(directory.join("Owned fixture.txt"), b"OK")
            .map_err(|error| error.to_string())?;
        let mut review = service
            .review_linux_folder(APP.into(), resource.key, resource.public_key, directory)
            .await?;
        review.ready().await?;
        review
            .preview_policy(FolderPolicy {
                version: 1,
                ceiling: FolderRights {
                    read: true,
                    write: false,
                },
                grants: vec![FolderGrant {
                    principal: FolderPrincipal::Account {
                        account: remote.account_id,
                    },
                    rights: FolderRights {
                        read: true,
                        write: false,
                    },
                }],
            })
            .await?;
        let export = review.start().await?;
        let context = export.projection().await?.context;
        let mut cursor = sdk(visitor.poll_events(0, 512).await)?
            .last()
            .map_or(0, |event| event.sequence);
        let operation = SessionOperationId {
            namespace: hex::encode(rand::random::<[u8; 16]>()),
            sequence: 1,
        };
        std::fs::write(
            pair.root().join("host-cleanup-open-intent.json"),
            serde_json::to_vec(&operation).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let opened = sdk(visitor
            .open_session_idempotent(
                operation,
                Target::AccountDevice {
                    public_key: local.account_id.clone(),
                    device_id: local.device_id.clone(),
                },
                wire::PROTOCOL,
                SessionTransport::ReliableStream,
                BTreeMap::from([
                    (
                        "centeral.live_folder.export_id".into(),
                        context.export_id.clone(),
                    ),
                    (
                        "centeral.live_folder.export_revision".into(),
                        context.revision.to_string(),
                    ),
                ]),
            )
            .await)?;
        let session = opened.id;
        let event = 'open: loop {
            for event in sdk(visitor
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await)?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(row) = &event.event
                    && row.id == session
                {
                    if row.status == SessionStatus::Open {
                        break 'open event;
                    }
                    check(
                        !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected),
                        "original host rejected session",
                    )?;
                }
            }
        };
        let Event::SessionChanged(opened) = &event.event else {
            return Err("original Open event absent".into());
        };
        let peer = sdk(visitor.session_peer(&session).await)?;
        check(
            peer.account_public_key == local.account_id
                && peer.device_id == local.device_id
                && peer.initiated_by_local,
            "actual original requester peer differs",
        )?;
        let mut requester = sdk(FolderRequester::adopt(
            remote.endpoint,
            RequestContext {
                registration: sdk(visitor.app_registration_binding().await)?
                    .ok_or("original registration absent")?,
                session: opened.clone(),
                peer,
                export_id: context.export_id,
                export_revision: context.revision,
            },
            event,
        )
        .await)?;
        let (request, rows) = sdk(requester
            .request(
                RequestOperation::Browse {
                    operation: FolderReadOperation::List {
                        directory: wire::ROOT_HANDLE.into(),
                        cursor: None,
                    },
                },
                Duration::from_secs(120),
            )
            .await)?;
        check(
            request == 1
                && matches!(rows.as_slice(), [FolderReadResult::Entries { entries, next_cursor: None }]
            if entries.len() == 1 && entries[0].name == "Owned fixture.txt" && entries[0].size == Some(2)),
            "actual original root listing differs",
        )?;
        sdk(requester.acknowledge(request))?;
        let hosting = export
            .owner
            .hosting
            .lock()
            .map_err(|_| "original hosting lock")?
            .clone()
            .ok_or("original hosting job absent")?;
        let provider = export
            .owner
            .provider_stop
            .lock()
            .map_err(|_| "original Provider lock")?
            .clone()
            .ok_or("original Provider job absent")?;
        let (entered, arrived) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        {
            let mut slot = export
                .owner
                .host_cleanup_test_gate
                .lock()
                .map_err(|_| "owned gate lock")?;
            check(slot.is_none(), "another gate already owns this export")?;
            *slot = Some(HostCleanupTestGate {
                session: session.clone(),
                entered,
                released,
            });
        }
        Ok(Prepared {
            export,
            requester,
            session,
            hosting,
            provider,
            entered: arrived,
            release,
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "owned actual host cleanup/Stop rendezvous; coordinator dispatch only"]
    async fn actual_host_cleanup_racing_stop_retains_original_jobs() {
        let mut pair = OwnedGoodputPair::new().expect("retained owned pair");
        let root = pair.root().to_path_buf();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let setup = tokio::time::timeout_at(
            deadline,
            AssertUnwindSafe(prepare(&mut pair)).catch_unwind(),
        )
        .await;
        let setup_status = match &setup {
            Ok(Ok(Ok(_))) => "ready",
            Ok(Ok(Err(_))) => "error",
            Ok(Err(_)) => "panic",
            Err(_) => "deadline",
        };
        let setup_error = match &setup {
            Ok(Ok(Err(error))) => Some(error.chars().take(512).collect::<String>()),
            _ => None,
        };
        let mut observation = serde_json::json!({"setup_completed":false,"setup_status":setup_status,
            "setup_error":setup_error});
        let mut regression_ok = false;
        let cleanup_ok;
        if let Ok(Ok(Ok(Prepared {
            export,
            mut requester,
            session,
            hosting,
            provider,
            mut entered,
            release,
        }))) = setup
        {
            let owner = export.owner.clone();
            let mut service = Some(export.service.clone());
            let mut release = Some(release);
            // Each future owns its original object and remains outside the timeout.
            // A timeout cancels only this waiter; cleanup resumes these same futures.
            let mut request_close =
                Some(Box::pin(
                    async move { requester.acknowledge_and_close().await },
                ));
            let mut stop = Some(Box::pin(async move { export.stop_and_join().await }));
            let mut close_result = None;
            let mut close_panicked = false;
            let mut stop_result = None;
            let mut stop_panicked = false;
            let mut gate_entered = false;
            let mut pending_after_first_poll = false;
            let mut sealed = false;
            let mut same_host = false;
            let mut late_rejected = false;
            let late_dispatched = AtomicBool::new(false);
            let race = tokio::time::timeout_at(
                deadline,
                AssertUnwindSafe(async {
                    tokio::join!(
                        async {
                            match AssertUnwindSafe(
                                request_close
                                    .as_mut()
                                    .expect("original Close future")
                                    .as_mut(),
                            )
                            .catch_unwind()
                            .await
                            {
                                Ok(result) => close_result = Some(result.is_ok()),
                                Err(_) => {
                                    close_panicked = true;
                                    close_result = Some(false);
                                }
                            }
                        },
                        async {
                            gate_entered = (&mut entered).await.is_ok();
                        }
                    );
                    std::future::poll_fn(|cx| {
                        match std::panic::catch_unwind(AssertUnwindSafe(|| {
                            stop.as_mut()
                                .expect("original Stop future")
                                .as_mut()
                                .poll(cx)
                        })) {
                            Ok(Poll::Ready(value)) => stop_result = Some(value),
                            Ok(Poll::Pending) => pending_after_first_poll = true,
                            Err(_) => stop_panicked = true,
                        }
                        Poll::Ready(())
                    })
                    .await;
                    sealed = owner.lifecycle.lock().is_ok_and(|sealed| *sealed)
                        && owner.stop.load(Ordering::Acquire);
                    same_host = owner.hosting.lock().is_ok_and(|job| {
                        job.as_ref().is_some_and(|job| Arc::ptr_eq(job, &hosting))
                    });
                    if sealed {
                        late_rejected = owner
                            .maintenance_job("late-owned-host-close-probe", || {
                                late_dispatched.store(true, Ordering::Release);
                                Job::new(tokio::spawn(async { Ok(()) }))
                            })
                            .is_err();
                    }
                    if let Some(release) = release.take() {
                        let _ = release.send(());
                    }
                    if stop_result.is_none() && !stop_panicked {
                        match AssertUnwindSafe(
                            stop.as_mut().expect("original Stop future").as_mut(),
                        )
                        .catch_unwind()
                        .await
                        {
                            Ok(value) => stop_result = Some(value),
                            Err(_) => stop_panicked = true,
                        }
                    }
                })
                .catch_unwind(),
            )
            .await;
            let race_completed = matches!(race, Ok(Ok(())));
            // Sender loss releases the gate; it never substitutes for a join.
            if let Some(release) = release.take() {
                let _ = release.send(());
            }
            observation = serde_json::json!({"setup_completed":true,"race_wait_completed":race_completed,
                "gate_entered":gate_entered,"requester_local_close_ok":close_result,
                "stop_pending_after_first_poll":pending_after_first_poll,
                "actual_sealed_and_stop_requested":sealed,"same_original_host":same_host,
                "close_future_panicked":close_panicked,"stop_future_panicked":stop_panicked,
                "final_local_closure_observed":false});
            let cleanup = tokio::time::timeout(Duration::from_secs(60), AssertUnwindSafe(async {
                if close_result.is_none() && !close_panicked {
                    match AssertUnwindSafe(request_close.as_mut().expect("original Close future").as_mut()).catch_unwind().await {
                        Ok(result) => close_result = Some(result.is_ok()),
                        Err(_) => { close_panicked = true; close_result = Some(false); }
                    }
                }
                if stop_result.is_none() && !stop_panicked {
                    match AssertUnwindSafe(stop.as_mut().expect("original Stop future").as_mut()).catch_unwind().await {
                        Ok(value) => stop_result = Some(value), Err(_) => stop_panicked = true,
                    }
                }
                check(!close_panicked && !stop_panicked, "original future panicked; ownership retained")?;
                let closure = stop_result.as_ref().ok_or("original Stop result absent")?;
                let (hosting_joined, hosting_result) = hosting.join().await;
                let (provider_joined, provider_result) = provider.join().await;
                let session_closed = service.as_ref().ok_or("original service observation absent")?
                    .state.lock().await.sessions.iter().any(|row|
                    row.id == session && matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected));
                let bytes_preserved = std::fs::read(root.join("owned-host-cleanup-root/Owned fixture.txt"))
                    .is_ok_and(|bytes| bytes == b"OK");
                let report_errors = closure.errors.iter().take(8).map(|error|
                    error.chars().take(512).collect::<String>()).collect::<Vec<_>>();
                observation = serde_json::json!({"setup_completed":true,
                    "owner":owner.diagnostic_owner,"export_id":owner.approved.id,"export_revision":owner.approved.revision,
                    "final_local_closure_observed":true,
                    "race_wait_completed":race_completed,"requester_local_close_ok":close_result,
                    "gate_entered":gate_entered,"stop_pending_after_first_poll":pending_after_first_poll,
                    "actual_sealed_and_stop_requested":sealed,"same_original_host":same_host,
                    "late_new_maintenance_rejected":late_rejected,"late_body_dispatched":late_dispatched.load(Ordering::Acquire),
                    "hosting_joined":hosting_joined,"hosting_result_ok":hosting_result.is_ok(),
                    "provider_joined":provider_joined,"provider_result_ok":provider_result.is_ok(),
                    "io_joined":closure.io_joined,"provider_outputs_settled":closure.provider_outputs_settled,
                    "notification_pending":closure.deferred_notification.is_some(),
                    "local_upload_cleanup_complete":closure.local_upload_cleanup_complete,
                    "can_release_current_owner":closure.can_release_current_owner(),
                    "session_closed":session_closed,"owned_source_bytes_preserved":bytes_preserved,
                    "stop_errors":report_errors,"stop_error_count":closure.errors.len(),
                    "errors_truncated":closure.errors.len()>8 || closure.errors.iter().any(|error| error.chars().count()>512)});
                regression_ok = race_completed && close_result == Some(true) && gate_entered
                    && pending_after_first_poll && sealed && same_host && late_rejected
                    && !late_dispatched.load(Ordering::Acquire) && hosting_joined && hosting_result.is_ok()
                    && provider_joined && provider_result.is_ok() && closure.is_closed()
                    && closure.can_release_current_owner() && closure.errors.is_empty()
                    && session_closed && bytes_preserved;
                check(closure.can_release_current_owner() && hosting_joined && provider_joined,
                    "original host/IO/Provider ownership unresolved before pair cleanup")?;
                // Only terminal, non-panicked original futures are dropped here.
                // Their outcomes are already retained above. Extra service/network
                // references must retire before the pair unwraps its own swarms.
                drop(request_close.take());
                drop(stop.take());
                drop(service.take());
                pair.cleanup().await
            }).catch_unwind()).await;
            cleanup_ok = matches!(cleanup, Ok(Ok(Ok(()))));
            if !cleanup_ok {
                // These heap futures retain the original objects even if an outer
                // cleanup deadline ends. Never replay Close or create another Stop.
                std::mem::forget(request_close);
                std::mem::forget(stop);
            }
        } else {
            cleanup_ok = matches!(
                tokio::time::timeout(
                    Duration::from_secs(60),
                    AssertUnwindSafe(pair.cleanup()).catch_unwind()
                )
                .await,
                Ok(Ok(Ok(())))
            );
        }
        let remaining = pair.owned_remaining();
        let passed = regression_ok && cleanup_ok && remaining.is_empty();
        let report = serde_json::json!({"passed":passed,"observation":observation,
            "ordinary_pair_cleanup_completed":cleanup_ok,"remaining_original_owners":remaining,
            "exercise_seconds":120,"cleanup_seconds":60,"physical_lan":false,
            "unproved_original_failure_cause":true,"specific_host_close_branch_not_asserted":true});
        let saved = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(root.join("host-cleanup-stop-race-result.json"))?;
            file.write_all(&serde_json::to_vec_pretty(&report).map_err(std::io::Error::other)?)?;
            file.write_all(b"\n")?;
            file.sync_all()
        })();
        if !cleanup_ok || !pair.owned_remaining().is_empty() {
            std::mem::forget(pair);
        }
        assert!(
            passed && saved.is_ok(),
            "actual host cleanup/Stop regression: {report}; receipt {saved:?}"
        );
    }
}
