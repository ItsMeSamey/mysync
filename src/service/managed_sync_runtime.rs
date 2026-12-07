//! Internal managed-folder execution. No IPC Request constructs these capabilities.
//! This module is a private candidate; source/actor/journal tests must pass before use.
use super::*;
use crate::backend::admission::{
    Admission, AdmissionFuture, AdmissionGuard, Dispatch, DispatchKind,
};
use centeral_sdk::managed_sync::{
    ManagedSyncBundle, ManagedSyncMode, ManagedSyncRequestRecord, ManagedSyncStatus,
};
use centeral_sdk::protocol::ResourceAccessRecord;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManagedSyncCursor {
    pub app_id: String,
    pub namespace: String,
    pub sequence: u64,
}
pub(super) fn cursor(record: &ManagedSyncRequestRecord) -> ManagedSyncCursor {
    ManagedSyncCursor {
        app_id: record.app_id.clone(),
        namespace: record.operation_id.namespace.clone(),
        sequence: record.operation_id.sequence,
    }
}

pub(super) use super::managed_run_reports::ExactSample as ManagedFolderReportSample;

impl CenteralService {
    pub async fn native_folder_action_publisher(
        &self,
        binding: &centeral_sdk::folder_run::NativeFolderBinding,
        key: &centeral_sdk::folder_run::NativeFolderActionKey,
    ) -> Option<centeral_sdk::folder_run::NativeFolderActionPublisher> {
        let state = self.state.lock().await;
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.managed_runtime.instance != binding.provider_instance
            || state.local_public_key != binding.account_public_key
        {
            return None;
        }
        self.managed_runtime
            .reports
            .lock()
            .ok()?
            .native_action_publisher(&state, binding, key)
    }
    pub async fn native_folder_provider_identity(&self) -> Option<(String, String)> {
        if self.local_package_principal.is_some() || self.managed_execution.is_some() {
            return None;
        }
        let state = self.state.lock().await;
        let _enrollment = self.managed_runtime.enrollment.lock().ok()?;
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        Some((
            state.local_public_key.clone(),
            self.managed_runtime.instance.clone(),
        ))
    }
    pub async fn enroll_native_folder_execution(
        &self,
        owner: &Arc<centeral_sdk::folder_run::NativeFolderExecution>,
    ) -> bool {
        if self.local_package_principal.is_some() || self.managed_execution.is_some() {
            return false;
        }
        let state = self.state.lock().await;
        let Ok(_enrollment) = self.managed_runtime.enrollment.lock() else {
            return false;
        };
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || owner.binding().provider_instance != self.managed_runtime.instance
        {
            return false;
        }
        let Ok(mut reports) = self.managed_runtime.reports.lock() else {
            return false;
        };
        reports.enroll_native(&state, owner)
    }
    pub async fn local_completed_view(
        &self,
        bundle: &centeral_sdk::folder_run::FolderRunBundle,
    ) -> Option<centeral_sdk::folder_run::LocalCompletedFolderView> {
        use centeral_sdk::folder_run::{CompletedFolderView, LocalCompletedFolderView};
        if self.local_package_principal.is_some() || self.managed_execution.is_some() {
            return None;
        }
        let state = self.state.lock().await;
        let _enrollment = self.managed_runtime.enrollment.lock().ok()?;
        let owners = self.managed_runtime.owners.lock().ok()?;
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let mut reports = self.managed_runtime.reports.lock().ok()?;
        let records: Vec<_> = state
            .resources
            .iter()
            .filter(|record| {
                record.key.app_id == bundle.app_id()
                    && ["files", "manifest", "entries"].iter().any(|role| {
                        record.key.resource_id == format!("sync/{}/{role}", bundle.set_id())
                    })
            })
            .cloned()
            .collect();
        let resources: [_; 3] = records.try_into().ok()?;
        let sample = reports.sample_exact(&state, &owners, bundle, &resources);
        match sample.query() {
            super::ManagedLocalRunStatus::Current {
                observation: super::ManagedLocalRunObservation::LocalCompleted(value),
                receipt_age,
                ..
            } => Some(LocalCompletedFolderView {
                view: CompletedFolderView::from(value.as_ref()),
                age: *receipt_age,
            }),
            _ => None,
        }
    }
    /// Read-only local evidence. The caller must hold this Provider's state
    /// guard and separately authorize its authenticated peer/session.
    pub(super) fn sample_managed_folder_report(
        &self,
        state: &ServiceState,
        bundle: &centeral_sdk::folder_run::FolderRunBundle,
        resources: &[centeral_sdk::protocol::ResourceRecord; 3],
    ) -> Option<ManagedFolderReportSample> {
        let _enrollment = self.managed_runtime.enrollment.lock().ok()?;
        let owners = self.managed_runtime.owners.lock().ok()?;
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let mut reports = self.managed_runtime.reports.lock().ok()?;
        Some(reports.sample_exact(state, &owners, bundle, resources))
    }

    /// Revalidate after transport capacity is reserved. No await or reentrant
    /// Provider operation is allowed in commit: it runs under the state,
    /// enrollment/closing, actual owner-map and report guards, then must return
    /// before delivery wait.
    pub(super) fn with_current_managed_folder_report<T>(
        &self,
        state: &ServiceState,
        sample: &ManagedFolderReportSample,
        commit: impl FnOnce(super::ManagedLocalRunStatus) -> T,
    ) -> Option<T> {
        let _enrollment = self.managed_runtime.enrollment.lock().ok()?;
        let owners = self.managed_runtime.owners.lock().ok()?;
        if self
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let mut reports = self.managed_runtime.reports.lock().ok()?;
        reports.with_current_sample(state, &owners, sample, commit)
    }
}

/// Fixed roles in the approved bundle, never arbitrary resource/application IDs.
pub enum ManagedSyncOperation {
    Bundle,
    FileGet {
        path: String,
    },
    FileGetRange {
        path: String,
        offset: u64,
        length: u32,
    },
    FilePut {
        path: String,
        bytes: Vec<u8>,
    },
    ManifestGetRange {
        offset: u64,
        length: u32,
        expected_hash: Option<String>,
    },
    EntriesRead {
        start: u64,
        limit: u32,
    },
    EntriesAppend {
        entry: Vec<u8>,
    },
}
#[derive(Debug)]
pub enum ManagedSyncReply {
    Bundle(Box<ManagedSyncBundle>),
    Value(Option<Vec<u8>>),
    ValueRange(centeral_sdk::ValueRange),
    Blocks(Vec<Vec<u8>>),
    Applied,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum OperationKind {
    Bundle,
    FileRead,
    FileWrite,
    ManifestRead,
    EntriesRead,
    EntriesWrite,
}
impl ManagedSyncOperation {
    fn kind(&self) -> OperationKind {
        match self {
            Self::Bundle => OperationKind::Bundle,
            Self::FileGet { .. } | Self::FileGetRange { .. } => OperationKind::FileRead,
            Self::FilePut { .. } => OperationKind::FileWrite,
            Self::ManifestGetRange { .. } => OperationKind::ManifestRead,
            Self::EntriesRead { .. } => OperationKind::EntriesRead,
            Self::EntriesAppend { .. } => OperationKind::EntriesWrite,
        }
    }
}
fn publishes(mode: ManagedSyncMode) -> bool {
    mode != ManagedSyncMode::ReceiveOnly
}
fn failure(message: &str) -> Box<Response> {
    Box::new(rejected("managed_execution", message))
}
fn text_error(response: Response) -> String {
    match response {
        Response::Error { code, message } => format!("{code}: {message}"),
        _ => "managed admission returned an unexpected response".into(),
    }
}

/// Runtime-only owner. Completed tasks are joined, not detached when a caller
/// drops its oneshot receiver. Panic/journal debt blocks successful Stop.
pub(super) struct ExecutionOwner {
    tasks: OwnedServiceTasks,
    admission: Arc<Semaphore>,
    serial: Mutex<()>,
    debt: std::sync::Mutex<BTreeMap<String, String>>,
    cycles: std::sync::Mutex<BTreeSet<String>>,
    cycle_changed: Notify,
}
impl Default for ExecutionOwner {
    fn default() -> Self {
        Self {
            tasks: Default::default(),
            admission: Arc::new(Semaphore::new(1)),
            serial: Default::default(),
            debt: Default::default(),
            cycles: Default::default(),
            cycle_changed: Notify::new(),
        }
    }
}
impl ExecutionOwner {
    fn debt(&self, message: String) {
        self.debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert("operation".into(), message);
    }
    fn journal_debt(&self, nonce: &str, message: String) {
        self.debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(format!("journal:{nonce}"), message);
    }
    fn require_no_unknown_debt(&self) -> Result<(), Box<Response>> {
        if self
            .debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key("operation")
        {
            Err(Box::new(rejected(
                "managed_cleanup_pending",
                "an interrupted operation still requires independent closure proof",
            )))
        } else {
            Ok(())
        }
    }
    fn cycle_debt(&self, nonce: &str, message: String) {
        self.debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(format!("cycle:{nonce}"), message);
    }
    async fn join(&self) -> Result<(), String> {
        self.tasks.join().await;
        loop {
            let changed = self.cycle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self
                .cycles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            {
                break;
            }
            changed.await;
        }
        let debt = self.debt.lock().unwrap_or_else(|p| p.into_inner());
        if debt.is_empty() {
            Ok(())
        } else {
            Err(debt.values().cloned().collect::<Vec<_>>().join("; "))
        }
    }
}
struct CompletionGuard {
    owner: Arc<ExecutionOwner>,
    finished: bool,
}
impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.owner
                .debt("managed operation was interrupted before cleanup completed".into());
        }
    }
}

pub(super) struct ManagedRuntime {
    pub(super) instance: String,
    payload_budget: Arc<Semaphore>,
    controls: Mutex<()>,
    owners: std::sync::Mutex<BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>>,
    pub(super) reports: std::sync::Mutex<super::managed_run_reports::Reports>,
    pub(super) closed: std::sync::atomic::AtomicBool,
    // Held only around enrollment/closing snapshots, never a join. bool means
    // exact cleanup recovery is allowed after an unsuccessful shutdown.
    pub(super) enrollment: std::sync::Mutex<bool>,
    #[cfg(test)]
    admission_test_hook: std::sync::Mutex<Option<Arc<ManagedAdmissionTestHook>>>,
    #[cfg(test)]
    reply_test_hook: std::sync::Mutex<Option<Arc<ManagedReplyTestHook>>>,
}
impl Default for ManagedRuntime {
    fn default() -> Self {
        Self {
            instance: format!("{:032x}", rand::random::<u128>()),
            payload_budget: Arc::new(Semaphore::new(32 * 1024 * 1024)),
            controls: Mutex::new(()),
            owners: Default::default(),
            reports: Default::default(),
            closed: std::sync::atomic::AtomicBool::new(false),
            enrollment: std::sync::Mutex::new(false),
            #[cfg(test)]
            admission_test_hook: Default::default(),
            #[cfg(test)]
            reply_test_hook: Default::default(),
        }
    }
}
impl ManagedRuntime {
    fn owner(
        &self,
        record: &ManagedSyncRequestRecord,
    ) -> Result<Arc<ExecutionOwner>, Box<Response>> {
        let _enrollment = self.enrollment.lock().unwrap_or_else(|p| p.into_inner());
        let mut owners = self.owners.lock().unwrap_or_else(|p| p.into_inner());
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(failure("Provider is retiring"));
        }
        if let Some(owner) = owners.get(&cursor(record)) {
            if let Ok(mut reports) = self.reports.lock() {
                reports.enroll(record, owner);
            }
            return Ok(owner.clone());
        }
        if owners.len() >= 1024 {
            return Err(failure("managed execution owner limit reached"));
        }
        let owner = Arc::new(ExecutionOwner::default());
        owners.insert(cursor(record), owner.clone());
        if let Ok(mut reports) = self.reports.lock() {
            reports.enroll(record, &owner);
        }
        Ok(owner)
    }
    pub(super) async fn shutdown(&self, state: &Arc<Mutex<ServiceState>>) -> Result<(), String> {
        let _controls = self.controls.lock().await;
        let owners = {
            let mut recovery_allowed = self.enrollment.lock().unwrap_or_else(|p| p.into_inner());
            *recovery_allowed = false;
            self.closed
                .store(true, std::sync::atomic::Ordering::Release);
            self.owners
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .values()
                .cloned()
                .collect::<Vec<_>>()
        };
        if let Ok(mut reports) = self.reports.lock() {
            reports.close();
        }
        let mut errors = Vec::new();
        for owner in owners {
            if let Err(error) = owner.join().await {
                errors.push(error);
            }
        }
        if !state.lock().await.managed_sync_cycles.is_empty() {
            errors.push("durable platform cycle receipts remain unresolved".into());
        }
        *self.enrollment.lock().unwrap_or_else(|p| p.into_inner()) = !errors.is_empty();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Non-serializable, Provider-generation-bound authority; fields are private.
#[derive(Clone)]
pub struct ManagedSyncLease {
    runtime: ServiceRuntime,
    service: CenteralService,
    record: ManagedSyncRequestRecord,
    owner: Arc<ExecutionOwner>,
}
impl ManagedSyncLease {
    pub fn record(&self) -> &ManagedSyncRequestRecord {
        &self.record
    }
    /// Current authorized local executor snapshot, not a remote peer report.
    /// Holds the existing state and actual owner map through observation. A
    /// retiring, replaced or no-longer-authorized binding returns Unknown.
    pub async fn local_run_status(&self) -> super::ManagedLocalRunStatus {
        use super::folder_run_status::Query;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Query::Unknown;
        }
        let state = self.service.state.lock().await;
        let runtime = &self.service.managed_runtime;
        let owners = runtime.owners.lock().unwrap_or_else(|p| p.into_inner());
        if runtime.closed.load(std::sync::atomic::Ordering::Acquire)
            || !owners
                .get(&cursor(&self.record))
                .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
        {
            return Query::Unknown;
        }
        let observed = runtime
            .reports
            .lock()
            .ok()
            .map(|mut reports| reports.query(&state, &owners, &self.record))
            .unwrap_or(Query::Unknown);
        if self.runtime.retirement.status() != RetirementStatus::Active {
            Query::Unknown
        } else {
            observed
        }
    }
    pub async fn begin_cycle(&self) -> Result<ManagedSyncCycle, Box<Response>> {
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err(failure("Provider is retiring"));
        }
        let mut state = self.service.state.lock().await;
        let _enrollment = self
            .service
            .managed_runtime
            .enrollment
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let current =
            managed_sync::lookup_record(&state, &self.record.app_id, &self.record.operation_id)?;
        if self.runtime.retirement.status() != RetirementStatus::Active
            || current != &self.record
            || current.status != ManagedSyncStatus::Approved
            || self
                .service
                .managed_runtime
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(failure("approval changed or attachment is stopping"));
        }
        managed_sync::validate_current_bundle(&state, &current.app_id, &current.intent)?;
        if state
            .managed_sync_cycles
            .iter()
            .chain(
                state
                    .managed_sync_completed_cycles
                    .iter()
                    .filter(|completed| !completed.acknowledged)
                    .map(|completed| &completed.receipt),
            )
            .any(|receipt| {
                receipt.app_id == self.record.app_id
                    && receipt.operation_id == self.record.operation_id
            })
        {
            return Err(failure(
                "an earlier platform cycle requires recovery or completion acknowledgement",
            ));
        }
        let predecessor_index = state
            .managed_sync_completed_cycles
            .iter()
            .position(|completed| {
                completed.acknowledged
                    && completed.receipt.app_id == self.record.app_id
                    && completed.receipt.operation_id == self.record.operation_id
            });
        if state.managed_sync_cycles.len() + state.managed_sync_completed_cycles.len()
            - usize::from(predecessor_index.is_some())
            >= 1024
        {
            return Err(failure("managed cycle receipt capacity reached"));
        }
        let receipt = ManagedSyncCycleReceipt {
            app_id: self.record.app_id.clone(),
            operation_id: self.record.operation_id.clone(),
            account: self.record.intent.expected_account.clone(),
            approval_revision: self.record.revision,
            selected_mode: self
                .record
                .selected_mode
                .ok_or_else(|| failure("approval has no direction"))?,
            attachment_id: self
                .record
                .attachment_id
                .clone()
                .ok_or_else(|| failure("approval has no attachment"))?,
            provider_instance: self.service.managed_runtime.instance.clone(),
            nonce: format!("{:032x}", rand::random::<u128>()),
        };
        let predecessor = predecessor_index
            .map(|index| (index, state.managed_sync_completed_cycles.remove(index)));
        state.managed_sync_cycles.push(receipt.clone());
        if let Err(error) = self.service.persist(&state) {
            state.managed_sync_cycles.pop();
            if let Some((index, completed)) = predecessor {
                state.managed_sync_completed_cycles.insert(index, completed);
            }
            return Err(Box::new(rejected("storage", &error)));
        }
        self.owner
            .cycles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(receipt.nonce.clone());
        let report = self
            .service
            .managed_runtime
            .reports
            .lock()
            .ok()
            .and_then(|mut reports| reports.begin(&self.record, &self.owner));
        Ok(ManagedSyncCycle {
            lease: self.clone(),
            receipt,
            report,
            live: true,
        })
    }
    async fn execute(
        &self,
        operation: ManagedSyncOperation,
        receipt: &ManagedSyncCycleReceipt,
    ) -> Result<ManagedSyncReply, Box<Response>> {
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err(failure("Provider is retiring"));
        }
        if !self
            .owner
            .debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
        {
            return Err(failure("managed attachment has unresolved cleanup debt"));
        }
        let call_permit = self
            .owner
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure("managed attachment already has an in-flight operation"))?;
        let weight = match &operation {
            ManagedSyncOperation::FilePut { bytes, .. } => bytes.len(),
            ManagedSyncOperation::EntriesAppend { entry } => entry.len(),
            _ => MAX_LOCAL_BINARY_PAYLOAD_BYTES,
        };
        if weight > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
            return Err(Box::new(rejected(
                "payload_too_large",
                "managed payload exceeds 3 MiB",
            )));
        }
        let memory_permit = self
            .service
            .managed_runtime
            .payload_budget
            .clone()
            .try_acquire_many_owned(weight.max(1) as u32)
            .map_err(|_| failure("managed operation memory budget is busy"))?;
        let service = self.service.clone();
        let expected = self.record.clone();
        let receipt = receipt.clone();
        let owner = self.owner.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        if !self.owner.tasks.spawn(async move {
            let call_guard = call_permit;
            let memory_guard = memory_permit;
            let mut completion = CompletionGuard {
                owner: owner.clone(),
                finished: false,
            };
            let serial_guard = owner.serial.lock().await;
            let kind = operation.kind();
            let admission = Arc::new(ExecutionAdmission {
                state: service.state.clone(),
                runtime: service.managed_runtime.clone(),
                expected,
                receipt,
                kind,
                base_path: service.base_path.clone(),
                state_key: service.state_key,
                prepared: std::sync::Mutex::new(None),
            });
            let mut scoped = service.clone();
            scoped.backends = service.backends.with_admission(admission.clone());
            scoped.managed_execution = Some(admission.clone());
            let result = admission.execute(&scoped, operation).await;
            if let Err(error) = admission.finish_journal() {
                owner.journal_debt(&admission.receipt.nonce, error);
            }
            completion.finished = true;
            // Receiving the reply permits the next sequential data call. Retire
            // the completed operation's guards before waking that caller; the
            // retained task may still be finishing on another runtime thread.
            drop(serial_guard);
            drop(completion);
            drop(memory_guard);
            drop(call_guard);
            let _ = send.send(result);
            #[cfg(test)]
            {
                let hook = service
                    .managed_runtime
                    .reply_test_hook
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                if let Some(hook) = hook {
                    hook.replied.notify_one();
                    hook.release.notified().await;
                }
            }
        }) {
            return Err(failure("managed attachment is stopping"));
        }
        receive
            .await
            .map_err(|_| failure("managed operation interrupted; cleanup remains owned"))?
    }
}

/// Durable correlation data, not a bearer capability or an app-facing RPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSyncCycleReceipt {
    pub app_id: String,
    pub operation_id: centeral_sdk::managed_sync::ManagedSyncOperationId,
    pub account: String,
    pub approval_revision: u64,
    pub selected_mode: ManagedSyncMode,
    pub attachment_id: String,
    pub provider_instance: String,
    pub nonce: String,
}
/// Exact finish/readback history, retained through an uncertain acknowledgement.
/// This is correlation data, not permission to execute a cycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSyncCycleCompletion {
    pub receipt: ManagedSyncCycleReceipt,
    pub acknowledged: bool,
}
/// Held by the real platform worker across local recovery, scanning and apply.
/// Finish records actual cleanup, independently of whether synchronization passed.
/// A conflict can finish Ok after its worker/journals are settled; cancellation,
/// lost callbacks and unresolved recovery are not successful acknowledgements.
pub struct ManagedSyncCycle {
    lease: ManagedSyncLease,
    receipt: ManagedSyncCycleReceipt,
    report: Option<super::folder_run_status::RunHandle>,
    live: bool,
}
impl ManagedSyncCycle {
    pub async fn execute(
        &self,
        operation: ManagedSyncOperation,
    ) -> Result<ManagedSyncReply, Box<Response>> {
        self.lease.execute(operation, &self.receipt).await
    }
    pub fn record(&self) -> &ManagedSyncRequestRecord {
        &self.lease.record
    }
    pub fn receipt(&self) -> &ManagedSyncCycleReceipt {
        &self.receipt
    }
    pub fn provider_instance(&self) -> &str {
        &self.receipt.provider_instance
    }
    pub async fn finish(self, local_cleanup: Result<(), String>) -> Result<(), Box<Response>> {
        self.finish_with_observation(local_cleanup, None).await
    }
    /// A report is optional and never replaces the ordinary cleanup barrier.
    /// Invalid/unavailable observation cannot convert committed data into failure.
    pub async fn finish_with_observation(
        mut self,
        local_cleanup: Result<(), String>,
        completion: Option<centeral_sdk::folder_run::FolderRunCompletion>,
    ) -> Result<(), Box<Response>> {
        if let Err(error) = local_cleanup {
            self.lease.owner.cycle_debt(
                &self.receipt.nonce,
                format!("platform cycle cleanup: {error}"),
            );
            self.release();
            return Err(failure("platform cleanup remains unresolved"));
        }
        // The worker must finish all calls before acknowledging local closure.
        let _call = self
            .lease
            .owner
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| failure("managed call owner closed"))?;
        ensure_bundle_intents_settled(&self.lease.service, &self.lease.record)
            .map_err(|error| rejected("managed_cleanup_pending", &error))?;
        let mut state = self.lease.service.state.lock().await;
        self.lease.owner.require_no_unknown_debt()?;
        remove_cycle_receipt(&self.lease.service, &mut state, &self.receipt)?;
        self.lease
            .owner
            .debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&format!("journal:{}", self.receipt.nonce));
        let completion = completion.filter(|_| self.runtime_current_for_report(&state));
        if let Ok(mut reports) = self.lease.service.managed_runtime.reports.lock() {
            reports.finish(self.report.as_ref(), completion);
        }
        self.report = None;
        drop(state);
        self.release();
        Ok(())
    }
    fn runtime_current_for_report(&self, state: &ServiceState) -> bool {
        self.lease.runtime.retirement.status() == RetirementStatus::Active
            && !self
                .lease
                .service
                .managed_runtime
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
            && super::managed_run_reports::current(state, &self.lease.record)
    }
    fn release(&mut self) {
        if let Some(report) = self.report.take()
            && let Ok(mut reports) = self.lease.service.managed_runtime.reports.lock()
        {
            reports.finish(Some(&report), None);
        }
        if self.live {
            self.live = false;
            self.lease
                .owner
                .cycles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.receipt.nonce);
            self.lease.owner.cycle_changed.notify_waiters();
        }
    }
}
impl Drop for ManagedSyncCycle {
    fn drop(&mut self) {
        if self.live {
            self.lease.owner.cycle_debt(
                &self.receipt.nonce,
                "platform cycle disappeared without actual local cleanup acknowledgement".into(),
            );
            self.release();
        }
    }
}
fn remove_cycle_receipt(
    service: &CenteralService,
    state: &mut ServiceState,
    receipt: &ManagedSyncCycleReceipt,
) -> Result<(), Box<Response>> {
    if state.local_public_key != receipt.account {
        return Err(failure("cycle account changed"));
    }
    let index = state
        .managed_sync_cycles
        .iter()
        .position(|saved| saved == receipt)
        .ok_or_else(|| failure("exact cycle receipt was not found"))?;
    if state.managed_sync_completed_cycles.len() >= 1024
        || state.managed_sync_completed_cycles.iter().any(|old| {
            old.receipt.app_id == receipt.app_id && old.receipt.operation_id == receipt.operation_id
        })
    {
        return Err(failure(
            "unacknowledged cycle completion already exists or completion capacity is exhausted",
        ));
    }
    let removed = state.managed_sync_cycles.remove(index);
    state
        .managed_sync_completed_cycles
        .push(ManagedSyncCycleCompletion {
            receipt: removed.clone(),
            acknowledged: false,
        });
    if let Err(error) = service.persist(state) {
        state.managed_sync_completed_cycles.pop();
        state.managed_sync_cycles.insert(index, removed);
        return Err(Box::new(rejected("storage", &error)));
    }
    Ok(())
}

pub(super) struct ExecutionAdmission {
    state: Arc<Mutex<ServiceState>>,
    runtime: Arc<ManagedRuntime>,
    expected: ManagedSyncRequestRecord,
    receipt: ManagedSyncCycleReceipt,
    kind: OperationKind,
    base_path: PathBuf,
    state_key: Option<[u8; 32]>,
    prepared: std::sync::Mutex<Option<PathBuf>>,
}
impl ExecutionAdmission {
    fn validate(&self, state: &ServiceState) -> Result<Vec<ResourceAccessRecord>, Box<Response>> {
        if self
            .runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(failure("Provider is retiring"));
        }
        let current =
            managed_sync::lookup_record(state, &self.expected.app_id, &self.expected.operation_id)?;
        if current != &self.expected || current.status != ManagedSyncStatus::Approved {
            return Err(failure("approval changed or attachment is not running"));
        }
        managed_sync::validate_current_bundle(state, &current.app_id, &current.intent)?;
        if !state.managed_sync_cycles.contains(&self.receipt) {
            return Err(failure("the exact platform cycle is no longer retained"));
        }
        let mode = current
            .selected_mode
            .ok_or_else(|| failure("approval has no direction"))?;
        if self.kind == OperationKind::FileRead && mode == ManagedSyncMode::SendOnly {
            return Err(failure(
                "send-only attachment cannot download file payloads",
            ));
        }
        if matches!(
            self.kind,
            OperationKind::FileWrite | OperationKind::EntriesWrite
        ) && !publishes(mode)
        {
            return Err(failure("receive-only attachment cannot publish"));
        }
        let access = current
            .intent
            .expected_bundle
            .iter()
            .map(|record| resource_access::current_access(state, record))
            .collect::<Vec<_>>();
        if access
            .iter()
            .any(|access| !access.can_read || (publishes(mode) && !access.can_write))
        {
            return Err(Box::new(rejected(
                "permission_denied",
                "current bundle rights do not permit this direction",
            )));
        }
        Ok(access)
    }
    fn resource(&self, kind: ResourceKind) -> Result<&ResourceRecord, Box<Response>> {
        self.expected
            .intent
            .expected_bundle
            .iter()
            .find(|record| record.kind == kind)
            .ok_or_else(|| failure("approved bundle is incomplete"))
    }
    pub(super) fn intent_provenance(
        &self,
        intent: &FileMutationIntent,
    ) -> Result<ManagedSyncCycleReceipt, String> {
        if self.kind != OperationKind::FileWrite
            || intent.resource.kind != ResourceKind::Hyperdrive
            || !self
                .expected
                .intent
                .expected_bundle
                .contains(&intent.resource)
            || !matches!(intent.operation, FileMutationIntentOperation::Put { .. })
        {
            return Err(
                "managed preparation differs from the selected file resource/operation".into(),
            );
        }
        Ok(self.receipt.clone())
    }
    pub(super) fn note_prepared(&self, handle: &FileMutationIntentHandle) -> Result<(), String> {
        if self.kind != OperationKind::FileWrite
            || handle.path.parent() != Some(managed_preparation_dir(&self.base_path).as_path())
        {
            return Err("unexpected managed file intent".into());
        }
        let mut prepared = self.prepared.lock().unwrap_or_else(|p| p.into_inner());
        if prepared.is_some() {
            return Err("managed operation attempted multiple file intents".into());
        }
        *prepared = Some(handle.path.clone());
        Ok(())
    }
    fn promote(&self) -> Result<(), String> {
        let prepared = self.prepared.lock().unwrap_or_else(|p| p.into_inner());
        let pending = prepared
            .as_ref()
            .ok_or_else(|| "managed file write has no durable preparation".to_string())?;
        let admitted = file_mutation_intent_dir(&self.base_path).join(
            pending
                .file_name()
                .ok_or("managed preparation has no filename")?,
        );
        let (_, intent) = load_file_mutation_intent(pending.clone(), self.state_key.as_ref())?;
        if intent.managed_cycle.as_ref() != Some(&self.receipt)
            || !self
                .expected
                .intent
                .expected_bundle
                .contains(&intent.resource)
            || !matches!(intent.operation, FileMutationIntentOperation::Put { .. })
        {
            return Err("managed preparation identity changed before admission".into());
        }
        if admitted.try_exists().map_err(|e| e.to_string())? {
            return Err("managed file intent destination already exists".into());
        }
        let directory = file_mutation_intent_dir(&self.base_path);
        #[cfg(unix)]
        let missing = missing_directory_chain(&directory);
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("create managed admission directory: {error}"))?;
        #[cfg(unix)]
        sync_created_directory_entries(&missing, "managed admission parent directory")?;
        std::fs::rename(pending, &admitted)
            .map_err(|e| format!("admit managed file intent: {e}"))?;
        sync_file_mutation_intent_directory(
            admitted
                .parent()
                .ok_or("managed file intent has no directory")?,
        )?;
        sync_file_mutation_intent_directory(
            pending
                .parent()
                .ok_or("managed preparation has no directory")?,
        )?;
        Ok(())
    }
    fn finish_journal(&self) -> Result<(), String> {
        let prepared = self.prepared.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pending) = prepared.as_ref() else {
            return Ok(());
        };
        let admitted = file_mutation_intent_dir(&self.base_path).join(
            pending
                .file_name()
                .ok_or("managed preparation has no filename")?,
        );
        if admitted.try_exists().map_err(|e| e.to_string())? {
            return Err(
                "admitted managed file write still has a recovery intent; Stop is incomplete"
                    .into(),
            );
        }
        // The separate preparation directory is never visited by ordinary recovery.
        if pending.try_exists().map_err(|error| error.to_string())? {
            let (_, intent) = load_file_mutation_intent(pending.clone(), self.state_key.as_ref())?;
            if intent.managed_cycle.as_ref() != Some(&self.receipt) {
                return Err("managed preparation identity changed".into());
            }
        }
        clear_file_mutation_intent(&FileMutationIntentHandle {
            path: pending.clone(),
        })
    }
    async fn execute(
        &self,
        service: &CenteralService,
        operation: ManagedSyncOperation,
    ) -> Result<ManagedSyncReply, Box<Response>> {
        let access = {
            let state = self.state.lock().await;
            self.validate(&state)?
        };
        let app_id = &self.expected.app_id;
        let response = match operation {
            ManagedSyncOperation::Bundle => {
                return Ok(ManagedSyncReply::Bundle(Box::new(ManagedSyncBundle {
                    approval: self.expected.clone(),
                    provider_instance: self.runtime.instance.clone(),
                    resources: self.expected.intent.expected_bundle.clone(),
                    access,
                })));
            }
            ManagedSyncOperation::FileGet { path } => {
                service
                    .file_operation(
                        app_id,
                        self.resource(ResourceKind::Hyperdrive)?
                            .key
                            .resource_id
                            .clone(),
                        FileOperation::Get(path),
                    )
                    .await
            }
            ManagedSyncOperation::FileGetRange {
                path,
                offset,
                length,
            } => {
                service
                    .file_operation(
                        app_id,
                        self.resource(ResourceKind::Hyperdrive)?
                            .key
                            .resource_id
                            .clone(),
                        FileOperation::GetRange(path, offset, length),
                    )
                    .await
            }
            ManagedSyncOperation::FilePut { path, bytes } => {
                service
                    .file_operation(
                        app_id,
                        self.resource(ResourceKind::Hyperdrive)?
                            .key
                            .resource_id
                            .clone(),
                        FileOperation::Put(path, Arc::new(bytes)),
                    )
                    .await
            }
            ManagedSyncOperation::EntriesRead { start, limit } => match service
                .read_log_range(self.resource(ResourceKind::AppendOnlyLog)?, start, limit)
                .await
            {
                Ok(blocks) => Response::Blocks(blocks),
                Err(error) => rejected("storage", &error),
            },
            ManagedSyncOperation::EntriesAppend { entry } => {
                if entry.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                    return Err(Box::new(rejected(
                        "payload_too_large",
                        "log block exceeds 3 MiB application IPC limit",
                    )));
                }
                match service
                    .append_local_core_mutation(self.resource(ResourceKind::AppendOnlyLog)?, entry)
                    .await
                {
                    Ok(_) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            ManagedSyncOperation::ManifestGetRange {
                offset,
                length,
                expected_hash,
            } => {
                if length > centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES
                    || offset.checked_add(u64::from(length)).is_none()
                {
                    return Err(Box::new(rejected("range", "invalid manifest range")));
                }
                if expected_hash.as_ref().is_some_and(|hash| {
                    hash.len() != 64
                        || !hash
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) {
                    return Err(Box::new(rejected(
                        "snapshot",
                        "expected hash must be lowercase SHA256 hex",
                    )));
                }
                let value = service
                    .materialize_kv_resource(self.resource(ResourceKind::KeyValue)?, "manifest")
                    .await
                    .map_err(|error| rejected("storage", &error))?;
                let hash = value
                    .as_ref()
                    .map(|bytes| hex::encode(Sha256::digest(bytes)));
                if expected_hash
                    .as_ref()
                    .is_some_and(|expected| hash.as_ref() != Some(expected))
                {
                    return Err(Box::new(rejected(
                        "snapshot_changed",
                        "manifest changed during snapshot read",
                    )));
                }
                let total_size = value.as_ref().map_or(0, |v| v.len() as u64);
                if value.is_some() && offset > total_size {
                    return Err(Box::new(rejected(
                        "range",
                        "manifest range starts past its end",
                    )));
                }
                let value = value.map(|value| {
                    let start = offset as usize;
                    let end = start.saturating_add(length as usize).min(value.len());
                    value[start..end].to_vec()
                });
                Response::ValueRange(centeral_sdk::ValueRange {
                    value,
                    content_hash: hash,
                    total_size,
                })
            }
        };
        match response {
            Response::Applied => Ok(ManagedSyncReply::Applied),
            Response::Value(value) => Ok(ManagedSyncReply::Value(value)),
            Response::ValueRange(value) => Ok(ManagedSyncReply::ValueRange(value)),
            Response::Blocks(blocks) => Ok(ManagedSyncReply::Blocks(blocks)),
            other => Err(Box::new(other)),
        }
    }
}
#[cfg(test)]
#[derive(Default)]
struct ManagedAdmissionTestHook {
    entered: Notify,
    release: Notify,
}

#[cfg(test)]
#[derive(Default)]
struct ManagedReplyTestHook {
    replied: Notify,
    release: Notify,
}

impl Admission for ExecutionAdmission {
    fn admit<'a>(&'a self, dispatch: &'a Dispatch) -> AdmissionFuture<'a> {
        Box::pin(async move {
            #[cfg(test)]
            if dispatch.kind == DispatchKind::FileWrite {
                let hook = self
                    .runtime
                    .admission_test_hook
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(hook) = hook {
                    hook.entered.notify_one();
                    hook.release.notified().await;
                }
            }
            let state = self.state.clone().lock_owned().await;
            self.validate(&state)
                .map_err(|response| text_error(*response))?;
            let expected = self
                .expected
                .intent
                .expected_bundle
                .iter()
                .find(|resource| {
                    self.base_path
                        .join("service")
                        .join("resources")
                        .join(storage_id(&resource.key))
                        == dispatch.path
                })
                .ok_or_else(|| {
                    "managed operation attempted storage outside its approved bundle".to_string()
                })?;
            let permitted = match self.kind {
                OperationKind::Bundle => false,
                OperationKind::FileRead => {
                    expected.kind == ResourceKind::Hyperdrive
                        && dispatch.kind == DispatchKind::FileRead
                }
                OperationKind::FileWrite => {
                    expected.kind == ResourceKind::Hyperdrive
                        && matches!(
                            dispatch.kind,
                            DispatchKind::FileWrite
                                | DispatchKind::FileRead
                                | DispatchKind::FileInventory
                        )
                }
                OperationKind::ManifestRead => {
                    expected.kind == ResourceKind::KeyValue && dispatch.kind == DispatchKind::Blocks
                }
                OperationKind::EntriesRead => {
                    expected.kind == ResourceKind::AppendOnlyLog
                        && dispatch.kind == DispatchKind::Blocks
                }
                OperationKind::EntriesWrite => {
                    expected.kind == ResourceKind::AppendOnlyLog
                        && matches!(dispatch.kind, DispatchKind::Blocks | DispatchKind::Append)
                }
            };
            if !permitted {
                return Err("managed storage command is outside the typed operation".into());
            }
            if dispatch.kind == DispatchKind::FileWrite {
                self.promote()?;
            }
            Ok(Box::new(state) as AdmissionGuard)
        })
    }
}

impl ServiceRuntime {
    fn managed_cleanup_service(&self) -> Result<&CenteralService, Box<Response>> {
        if self.retirement.status() == RetirementStatus::Closed {
            return Err(failure("Provider is closed"));
        }
        self.tasks
            .managed_service
            .as_ref()
            .ok_or_else(|| failure("runtime has no managed execution service"))
    }
    fn managed_service(&self) -> Result<&CenteralService, Box<Response>> {
        if self.retirement.status() != RetirementStatus::Active {
            return Err(failure("Provider is retiring"));
        }
        self.tasks
            .managed_service
            .as_ref()
            .ok_or_else(|| failure("runtime has no managed execution service"))
    }
    pub async fn list_managed_sync_requests(
        &self,
        after: Option<&ManagedSyncCursor>,
        limit: usize,
    ) -> Result<Vec<ManagedSyncRequestRecord>, Box<Response>> {
        if !(1..=64).contains(&limit) {
            return Err(failure("managed request page size must be 1 through 64"));
        }
        let service = self.managed_service()?;
        let state = service.state.lock().await;
        Ok(state
            .managed_sync_requests
            .values()
            .flat_map(|namespaces| namespaces.values())
            .flat_map(|namespace| namespace.records.values())
            .filter(|record| after.is_none_or(|after| cursor(record) > *after))
            .take(limit)
            .cloned()
            .collect())
    }
    /// The caller must durably retain its local attachment intent before this CAS.
    /// A lost reply retries the same expected request, attachment ID and direction.
    pub async fn approve_managed_sync(
        &self,
        expected: &ManagedSyncRequestRecord,
        attachment_id: String,
        mode: ManagedSyncMode,
    ) -> Result<ManagedSyncLease, Box<Response>> {
        if attachment_id.len() != 32
            || !attachment_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(failure("invalid local attachment identity"));
        }
        let service = self.managed_service()?;
        let _controls = service.managed_runtime.controls.lock().await;
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.retirement.status() != RetirementStatus::Active
        {
            return Err(failure(
                "Provider retired while waiting for managed control",
            ));
        }
        let mut state = service.state.lock().await;
        let current =
            managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?.clone();
        managed_sync::validate_current_bundle(&state, &current.app_id, &current.intent)?;
        if state
            .managed_sync_requests
            .values()
            .flat_map(|namespaces| namespaces.values())
            .flat_map(|namespace| namespace.records.values())
            .any(|record| {
                cursor(record) != cursor(&current)
                    && record.attachment_id.as_ref() == Some(&attachment_id)
            })
        {
            return Err(failure(
                "attachment identity is already bound to another request",
            ));
        }
        if publishes(mode)
            && current
                .intent
                .expected_bundle
                .iter()
                .any(|resource| !resource_access::current_access(&state, resource).can_write)
        {
            return Err(Box::new(rejected(
                "permission_denied",
                "current bundle is not writable",
            )));
        }
        if state
            .managed_sync_cycles
            .iter()
            .chain(
                state
                    .managed_sync_completed_cycles
                    .iter()
                    .filter(|completed| !completed.acknowledged)
                    .map(|completed| &completed.receipt),
            )
            .any(|receipt| {
                receipt.app_id == current.app_id && receipt.operation_id == current.operation_id
            })
        {
            return Err(failure(
                "a retained platform cycle must finish, recover and be acknowledged before approval",
            ));
        }
        let record = if current.status == ManagedSyncStatus::Approved
            && current.attachment_id.as_ref() == Some(&attachment_id)
            && current.selected_mode == Some(mode)
            && current.app_id == expected.app_id
            && current.operation_id == expected.operation_id
            && current.intent == expected.intent
            && (current == *expected
                || (matches!(
                    expected.status,
                    ManagedSyncStatus::Pending | ManagedSyncStatus::Paused
                ) && expected.revision.checked_add(1) == Some(current.revision)))
        {
            current
        } else {
            if current != *expected
                || !matches!(
                    current.status,
                    ManagedSyncStatus::Pending | ManagedSyncStatus::Paused
                )
            {
                return Err(failure("request changed or cannot be approved"));
            }
            if current
                .attachment_id
                .as_ref()
                .is_some_and(|old| old != &attachment_id)
            {
                return Err(failure("existing attachment identity cannot be replaced"));
            }
            let mut next = current.clone();
            next.revision = next
                .revision
                .checked_add(1)
                .ok_or_else(|| failure("request revision exhausted"))?;
            next.status = ManagedSyncStatus::Approved;
            next.attachment_id = Some(attachment_id);
            next.selected_mode = Some(mode);
            persist_transition(service, &mut state, next.clone())?;
            next
        };
        let owner = service.managed_runtime.owner(&record)?;
        drop(state);
        Ok(ManagedSyncLease {
            runtime: self.clone(),
            service: service.clone(),
            record,
            owner,
        })
    }
    /// Stop/pause gates new dispatch first; only actual joined owners and settled
    /// journals permit the completion status. Public Cancel alone is not this barrier.
    pub async fn stop_managed_sync(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        self.drain_managed_sync(expected, ManagedSyncStatus::Stopped)
            .await
    }
    pub async fn pause_managed_sync(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        if !matches!(
            expected.status,
            ManagedSyncStatus::Approved | ManagedSyncStatus::Pausing | ManagedSyncStatus::Paused
        ) {
            return Err(failure(
                "only an approved or already pausing attachment can be paused",
            ));
        }
        self.drain_managed_sync(expected, ManagedSyncStatus::Paused)
            .await
    }
    async fn drain_managed_sync(
        &self,
        expected: &ManagedSyncRequestRecord,
        target: ManagedSyncStatus,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        let service = self.managed_service()?;
        let controls = service.managed_runtime.controls.lock().await;
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.retirement.status() != RetirementStatus::Active
        {
            return Err(failure("Provider retired while waiting for managed drain"));
        }
        let intermediate = if target == ManagedSyncStatus::Paused {
            ManagedSyncStatus::Pausing
        } else {
            ManagedSyncStatus::Stopping
        };
        let stopping = {
            let mut state = service.state.lock().await;
            let current =
                managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?
                    .clone();
            if current != *expected {
                return Err(failure("request changed before Stop"));
            }
            if current.status == target {
                return Ok(current);
            }
            if !matches!(
                current.status,
                ManagedSyncStatus::Approved
                    | ManagedSyncStatus::Paused
                    | ManagedSyncStatus::Pausing
                    | ManagedSyncStatus::Stopping
                    | ManagedSyncStatus::NeedsReview
            ) {
                return Err(failure("request has no stoppable attachment"));
            }
            if target == ManagedSyncStatus::Paused && current.status == ManagedSyncStatus::Stopping
            {
                return Err(failure("Stop or cancellation cannot be converted to Pause"));
            }
            if current.status == intermediate {
                current
            } else {
                let mut next = current;
                next.revision = next
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| failure("request revision exhausted"))?;
                next.status = intermediate;
                persist_transition(service, &mut state, next.clone())?;
                next
            }
        };
        // Competing Stop/Cancel can advance Pausing to Stopping while an actual
        // cycle drains. The final full-record CAS below preserves that winner.
        drop(controls);
        let owner = service
            .managed_runtime
            .owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cursor(&stopping))
            .cloned();
        if let Some(owner) = owner {
            owner
                .join()
                .await
                .map_err(|error| rejected("managed_cleanup_pending", &error))?;
        }
        let _controls = service.managed_runtime.controls.lock().await;
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(failure("Provider retired while draining this attachment"));
        }
        ensure_bundle_intents_settled(service, &stopping)
            .map_err(|error| rejected("managed_cleanup_pending", &error))?;
        let mut state = service.state.lock().await;
        if state.managed_sync_cycles.iter().any(|receipt| {
            receipt.app_id == stopping.app_id && receipt.operation_id == stopping.operation_id
        }) {
            return Err(Box::new(rejected(
                "managed_cleanup_pending",
                "durable platform cycle requires exact recovery acknowledgement",
            )));
        }
        if managed_sync::lookup_record(&state, &stopping.app_id, &stopping.operation_id)?
            != &stopping
        {
            return Err(failure("request changed while stopping"));
        }
        let mut stopped = stopping;
        stopped.revision = stopped
            .revision
            .checked_add(1)
            .ok_or_else(|| failure("request revision exhausted"))?;
        stopped.status = target;
        persist_transition(service, &mut state, stopped.clone())?;
        service
            .managed_runtime
            .owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&cursor(&stopped));
        Ok(stopped)
    }
}
fn persist_transition(
    service: &CenteralService,
    state: &mut ServiceState,
    next: ManagedSyncRequestRecord,
) -> Result<(), Box<Response>> {
    let previous = state
        .managed_sync_requests
        .get(&next.app_id)
        .and_then(|namespaces| namespaces.get(&next.operation_id.namespace))
        .cloned();
    state
        .managed_sync_requests
        .get_mut(&next.app_id)
        .and_then(|namespaces| namespaces.get_mut(&next.operation_id.namespace))
        .ok_or_else(|| failure("managed namespace disappeared"))?
        .records
        .insert(next.operation_id.sequence, next.clone());
    if let Err(error) = service.persist(state) {
        managed_sync::restore_namespace(
            state,
            &next.app_id,
            &next.operation_id.namespace,
            previous,
        );
        return Err(Box::new(rejected("storage", &error)));
    }
    Ok(())
}

pub(super) fn managed_preparation_dir(base: &Path) -> PathBuf {
    base.join("service").join("managed-file-preparations")
}
fn ensure_bundle_intents_settled(
    service: &CenteralService,
    expected: &ManagedSyncRequestRecord,
) -> Result<(), String> {
    // Conservative: an ordinary caller can also have an unresolved write to this
    // exact bundle. Never delete that caller's intent or call it our completion.
    let mut count = 0usize;
    for directory in [
        file_mutation_intent_dir(&service.base_path),
        managed_preparation_dir(&service.base_path),
    ] {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("inspect managed cleanup journal: {error}")),
        };
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or("non-UTF8 managed cleanup journal entry")?;
            if name.starts_with('.') && name.ends_with(".tmp") {
                continue;
            }
            count += 1;
            if count > MAX_FILE_MUTATION_INTENTS {
                return Err("managed cleanup journal exceeds provider bound".into());
            }
            if !entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_file()
            {
                return Err("managed cleanup journal contains a non-file entry".into());
            }
            let (_, intent) = load_file_mutation_intent(entry.path(), service.state_key.as_ref())?;
            if expected
                .intent
                .expected_bundle
                .iter()
                .any(|resource| resource.key == intent.resource.key)
            {
                return Err("an approved-bundle storage intent remains unresolved; no cleanup completion is inferred".into());
            }
        }
    }
    Ok(())
}

pub(super) fn valid_cycles(state: &ServiceState) -> bool {
    if state.managed_sync_cycles.len() + state.managed_sync_completed_cycles.len() > 1024 {
        return false;
    }
    let mut requests = BTreeSet::new();
    let mut nonces = BTreeSet::new();
    for (receipt, completed, acknowledged) in state
        .managed_sync_cycles
        .iter()
        .map(|receipt| (receipt, false, false))
        .chain(
            state
                .managed_sync_completed_cycles
                .iter()
                .map(|completed| (&completed.receipt, true, completed.acknowledged)),
        )
    {
        if !valid_hex32(&receipt.nonce)
            || !valid_hex32(&receipt.provider_instance)
            || !valid_hex32(&receipt.attachment_id)
            || receipt.approval_revision == 0
            || !nonces.insert(&receipt.nonce)
            || !requests.insert((&receipt.app_id, &receipt.operation_id))
        {
            return false;
        }
        let Ok(record) = managed_sync::lookup_record(state, &receipt.app_id, &receipt.operation_id)
        else {
            return false;
        };
        if (!completed && record.status.is_terminal())
            || record.revision < receipt.approval_revision
            || record.intent.expected_account != receipt.account
            || record.attachment_id.as_ref() != Some(&receipt.attachment_id)
            || (!acknowledged && record.selected_mode != Some(receipt.selected_mode))
        {
            return false;
        }
    }
    true
}
fn valid_hex32(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Only the trusted main application receives this shell-bound capability.
/// It retains the actual runtime; an endpoint/app ID cannot construct one.
#[derive(Clone)]
pub struct ManagedSyncController {
    runtime: ServiceRuntime,
}
impl ServiceRuntime {
    pub fn managed_sync_controller(&self) -> ManagedSyncController {
        ManagedSyncController {
            runtime: self.clone(),
        }
    }
}
impl ManagedSyncController {
    pub async fn observe_native_folder_report(
        &self,
        binding: &centeral_sdk::folder_run::NativeFolderBinding,
        target: &centeral_sdk::native_folder_session::NativeFolderPeerTarget,
    ) -> Option<super::NativeReportLifetime> {
        let service = self.runtime.managed_service().ok()?;
        let observation = service.observe_native_report(binding, target).await?;
        (self.runtime.retirement.status() == RetirementStatus::Active).then_some(observation)
    }
    pub async fn native_folder_action_publisher(
        &self,
        binding: &centeral_sdk::folder_run::NativeFolderBinding,
        key: &centeral_sdk::folder_run::NativeFolderActionKey,
    ) -> Option<centeral_sdk::folder_run::NativeFolderActionPublisher> {
        let service = self.runtime.managed_service().ok()?;
        let publisher = service.native_folder_action_publisher(binding, key).await?;
        (self.runtime.retirement.status() == RetirementStatus::Active).then_some(publisher)
    }
    pub async fn open_native_folder_session(
        &self,
        app_id: String,
        context: centeral_sdk::native_folder_session::NativeFolderSessionContext,
    ) -> centeral_sdk::Result<
        Box<dyn centeral_sdk::native_folder_session::NativeFolderSessionHandler>,
    > {
        let service = self
            .runtime
            .managed_service()
            .map_err(|_| centeral_sdk::Error::Protocol("original Provider unavailable".into()))?;
        let handler = service
            .open_native_execution_session(&app_id, context)
            .await?;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            drop(handler);
            return Err(centeral_sdk::Error::Protocol(
                "original Provider retired".into(),
            ));
        }
        Ok(handler)
    }
    pub async fn local_completed_view(
        &self,
        bundle: &centeral_sdk::folder_run::FolderRunBundle,
    ) -> Option<centeral_sdk::folder_run::LocalCompletedFolderView> {
        let service = self.runtime.managed_service().ok()?;
        let value = service.local_completed_view(bundle).await?;
        (self.runtime.retirement.status() == RetirementStatus::Active).then_some(value)
    }
    pub async fn native_folder_provider_identity(&self) -> Option<(String, String)> {
        let service = self.runtime.managed_service().ok()?;
        let identity = service.native_folder_provider_identity().await?;
        (self.runtime.retirement.status() == RetirementStatus::Active).then_some(identity)
    }
    pub async fn enroll_native_folder_execution(
        &self,
        owner: &Arc<centeral_sdk::folder_run::NativeFolderExecution>,
    ) -> bool {
        let Ok(service) = self.runtime.managed_service() else {
            return false;
        };
        let enrolled = service.enroll_native_folder_execution(owner).await;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            owner.retire();
            return false;
        }
        enrolled
    }
    pub async fn peer_completed_run_report(
        &self,
        target: super::PeerManagedRunTarget,
        bundle: centeral_sdk::folder_run::FolderRunBundle,
    ) -> Result<super::PeerManagedRunReport, super::PeerManagedRunUnavailable> {
        let service = self
            .runtime
            .managed_service()
            .map_err(|_| super::PeerManagedRunUnavailable::Unavailable)?;
        let result = service.peer_completed_run_report(target, bundle).await;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err(super::PeerManagedRunUnavailable::Unavailable);
        }
        result
    }
    pub async fn peer_completed_folder_view(
        &self,
        target: super::PeerManagedRunTarget,
        bundle: centeral_sdk::folder_run::FolderRunBundle,
    ) -> Result<super::CompletedFolderReport, super::PeerManagedRunUnavailable> {
        let service = self
            .runtime
            .managed_service()
            .map_err(|_| super::PeerManagedRunUnavailable::Unavailable)?;
        let result = service.peer_completed_folder_report(target, bundle).await;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err(super::PeerManagedRunUnavailable::Unavailable);
        }
        result
    }
    /// An explicit peer-reported local observation; this does not create an
    /// executor, grant access, start a run, or establish global convergence.
    pub async fn peer_run_status(
        &self,
        target: super::PeerManagedRunTarget,
        bundle: centeral_sdk::folder_run::FolderRunBundle,
    ) -> Result<super::PeerManagedRunReport, super::PeerManagedRunUnavailable> {
        let service = self
            .runtime
            .managed_service()
            .map_err(|_| super::PeerManagedRunUnavailable::Unavailable)?;
        let result = service.peer_managed_run_report(target, bundle).await;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err(super::PeerManagedRunUnavailable::Unavailable);
        }
        result
    }

    pub fn provider_instance(&self) -> Result<String, Box<Response>> {
        Ok(self
            .runtime
            .managed_service()?
            .managed_runtime
            .instance
            .clone())
    }
    pub async fn list_requests(
        &self,
        after: Option<&ManagedSyncCursor>,
        limit: usize,
    ) -> Result<Vec<ManagedSyncRequestRecord>, Box<Response>> {
        self.runtime.list_managed_sync_requests(after, limit).await
    }
    /// Read-only observations for existing owners only. This never calls lease(),
    /// enrolls a new executor, begins a cycle, or touches the durable registry.
    /// Use the same bounded page size as request listing; empty input is empty.
    pub async fn local_run_statuses(
        &self,
        expected: &[ManagedSyncRequestRecord],
    ) -> Result<Vec<super::ManagedLocalRunStatus>, Box<Response>> {
        use super::folder_run_status::Query;
        if expected.len() > 64 {
            return Err(failure("local report page size must not exceed 64"));
        }
        if expected.is_empty() {
            return Ok(Vec::new());
        }
        let service = self.runtime.managed_service()?;
        let state = service.state.lock().await;
        let owners = service
            .managed_runtime
            .owners
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.runtime.retirement.status() != RetirementStatus::Active
        {
            return Ok(vec![Query::Unknown; expected.len()]);
        }
        let observed = service
            .managed_runtime
            .reports
            .lock()
            .ok()
            .map(|mut reports| reports.query_many(&state, &owners, expected))
            .unwrap_or_else(|| vec![Query::Unknown; expected.len()]);
        if self.runtime.retirement.status() != RetirementStatus::Active {
            Ok(vec![Query::Unknown; expected.len()])
        } else {
            Ok(observed)
        }
    }

    pub async fn approve(
        &self,
        expected: &ManagedSyncRequestRecord,
        attachment_id: String,
        mode: ManagedSyncMode,
    ) -> Result<ManagedSyncLease, Box<Response>> {
        self.runtime
            .approve_managed_sync(expected, attachment_id, mode)
            .await
    }
    pub async fn lease(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncLease, Box<Response>> {
        let service = self.runtime.managed_service()?;
        let _controls = service.managed_runtime.controls.lock().await;
        let state = service.state.lock().await;
        if managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?
            != expected
            || expected.status != ManagedSyncStatus::Approved
        {
            return Err(failure("the exact request is not currently approved"));
        }
        managed_sync::validate_current_bundle(&state, &expected.app_id, &expected.intent)?;
        let owner = service.managed_runtime.owner(expected)?;
        Ok(ManagedSyncLease {
            runtime: self.runtime.clone(),
            service: service.clone(),
            record: expected.clone(),
            owner,
        })
    }
    pub async fn pause(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        self.runtime.pause_managed_sync(expected).await
    }
    pub async fn resume(
        &self,
        expected: &ManagedSyncRequestRecord,
        mode: ManagedSyncMode,
    ) -> Result<ManagedSyncLease, Box<Response>> {
        if expected.status != ManagedSyncStatus::Paused {
            return Err(failure("resume requires the exact paused request"));
        }
        let attachment = expected
            .attachment_id
            .clone()
            .ok_or_else(|| failure("paused request has no attachment"))?;
        self.runtime
            .approve_managed_sync(expected, attachment, mode)
            .await
    }
    pub async fn stop(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        self.runtime.stop_managed_sync(expected).await
    }
    pub async fn decline(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<ManagedSyncRequestRecord, Box<Response>> {
        let service = self.runtime.managed_service()?;
        let _controls = service.managed_runtime.controls.lock().await;
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.runtime.retirement.status() != RetirementStatus::Active
        {
            return Err(failure(
                "Provider retired while waiting for managed control",
            ));
        }
        let mut state = service.state.lock().await;
        if managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?
            != expected
            || expected.status != ManagedSyncStatus::Pending
        {
            return Err(failure("only the exact pending request can be declined"));
        }
        let mut next = expected.clone();
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| failure("request revision exhausted"))?;
        next.status = ManagedSyncStatus::Declined;
        persist_transition(service, &mut state, next.clone())?;
        Ok(next)
    }
    /// Read exact finish/acknowledgement history. None is not a completion claim.
    pub async fn completed_cycle(
        &self,
        receipt: &ManagedSyncCycleReceipt,
    ) -> Result<Option<ManagedSyncCycleCompletion>, Box<Response>> {
        let service = self.runtime.managed_cleanup_service()?;
        let state = service.state.lock().await;
        validate_receipt_request(&state, receipt)?;
        Ok(state
            .managed_sync_completed_cycles
            .iter()
            .find(|saved| &saved.receipt == receipt)
            .cloned())
    }
    /// Call after durable platform closure. Exact acknowledgement remains
    /// readable until the next legitimate cycle or terminal-request retirement;
    /// losing this reply cannot erase the only proof of acknowledgement.
    pub async fn acknowledge_cycle_completion(
        &self,
        receipt: &ManagedSyncCycleReceipt,
    ) -> Result<(), Box<Response>> {
        let service = self.runtime.managed_cleanup_service()?;
        let mut state = service.state.lock().await;
        validate_receipt_request(&state, receipt)?;
        if state.managed_sync_cycles.iter().any(|active| {
            active.app_id == receipt.app_id && active.operation_id == receipt.operation_id
        }) {
            return Err(failure(
                "a platform cycle is active; prior completion is no longer acknowledgement authority",
            ));
        }
        let index = state
            .managed_sync_completed_cycles
            .iter()
            .position(|saved| &saved.receipt == receipt)
            .ok_or_else(|| failure("the exact cycle completion was not retained"))?;
        if state.managed_sync_completed_cycles[index].acknowledged {
            return Ok(());
        }
        state.managed_sync_completed_cycles[index].acknowledged = true;
        if let Err(error) = service.persist(&state) {
            state.managed_sync_completed_cycles[index].acknowledged = false;
            return Err(Box::new(rejected("storage", &error)));
        }
        Ok(())
    }
    /// Query one exact request's durable local-cycle debt. This does not admit
    /// data operations or settle any local filesystem/SAF journal.
    pub async fn recovery_receipt(
        &self,
        expected: &ManagedSyncRequestRecord,
    ) -> Result<Option<ManagedSyncCycleReceipt>, Box<Response>> {
        let service = self.runtime.managed_cleanup_service()?;
        let state = service.state.lock().await;
        if managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?
            != expected
        {
            return Err(failure("request changed before recovery review"));
        }
        Ok(state
            .managed_sync_cycles
            .iter()
            .find(|receipt| {
                receipt.app_id == expected.app_id && receipt.operation_id == expected.operation_id
            })
            .cloned())
    }
    /// Acquire an acknowledgement-only owner for recovery of the same local
    /// journal. The platform must check its durable root/SAF binding first and
    /// actually reconcile it. This capability has no execute/upload method.
    pub async fn recover_cycle(
        &self,
        expected: &ManagedSyncRequestRecord,
        receipt: &ManagedSyncCycleReceipt,
    ) -> Result<ManagedSyncRecovery, Box<Response>> {
        let service = self.runtime.managed_cleanup_service()?;
        let state = service.state.lock().await;
        if managed_sync::lookup_record(&state, &expected.app_id, &expected.operation_id)?
            != expected
            || receipt.app_id != expected.app_id
            || receipt.operation_id != expected.operation_id
            || expected.intent.expected_account != receipt.account
            || expected.attachment_id.as_ref() != Some(&receipt.attachment_id)
            || expected.selected_mode != Some(receipt.selected_mode)
            || !state.managed_sync_cycles.contains(receipt)
        {
            return Err(failure("recovery receipt no longer matches the attachment"));
        }
        let recovery_allowed = service
            .managed_runtime
            .enrollment
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            && !*recovery_allowed
        {
            return Err(failure(
                "Provider is closing; exact recovery is available after its current closure attempt returns",
            ));
        }
        let owner = {
            let mut owners = service
                .managed_runtime
                .owners
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !owners.contains_key(&cursor(expected)) && owners.len() >= 1024 {
                return Err(failure("managed recovery owner capacity reached"));
            }
            owners
                .entry(cursor(expected))
                .or_insert_with(|| Arc::new(ExecutionOwner::default()))
                .clone()
        };
        if !owner.tasks.is_finished() {
            return Err(failure("the existing operation owner has not closed"));
        }
        let permit = owner
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure("managed recovery is already owned"))?;
        let token = format!("recovery:{:032x}", rand::random::<u128>());
        {
            let mut cycles = owner.cycles.lock().unwrap_or_else(|p| p.into_inner());
            if !cycles.is_empty() {
                return Err(failure("the existing cycle owner has not closed"));
            }
            cycles.insert(token.clone());
        }
        Ok(ManagedSyncRecovery {
            runtime: self.runtime.clone(),
            expected: expected.clone(),
            receipt: receipt.clone(),
            owner,
            _permit: permit,
            token: Some(token),
        })
    }
}
pub struct ManagedSyncRecovery {
    runtime: ServiceRuntime,
    expected: ManagedSyncRequestRecord,
    receipt: ManagedSyncCycleReceipt,
    owner: Arc<ExecutionOwner>,
    _permit: tokio::sync::OwnedSemaphorePermit,
    token: Option<String>,
}
/// Correlation data for a locally owned journal; it grants no resource access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedSyncRecoveryBinding {
    pub approval: ManagedSyncRequestRecord,
    pub provider_instance: String,
    pub receipt: ManagedSyncCycleReceipt,
}
impl ManagedSyncRecovery {
    /// Synchronous preflight for a synchronous local-journal recovery batch.
    /// Busy state fails without waiting; no caller holds this state guard while
    /// touching local files. The exclusive recovery owner remains held throughout.
    /// Remote permission changes do not grant new work: this token can only
    /// settle the already-owned local journal and has no data/publishing method.
    pub fn validate(&self) -> Result<ManagedSyncRecoveryBinding, Box<Response>> {
        let service = self.runtime.managed_cleanup_service()?;
        let state = service
            .state
            .try_lock()
            .map_err(|_| failure("Provider state is busy; retry recovery preflight"))?;
        let current = managed_sync::lookup_record(
            &state,
            &self.expected.app_id,
            &self.expected.operation_id,
        )?;
        if state.local_public_key != self.receipt.account
            || !state.managed_sync_cycles.contains(&self.receipt)
            || current.intent != self.expected.intent
            || current.attachment_id != self.expected.attachment_id
            || current.selected_mode != Some(self.receipt.selected_mode)
            || current.revision < self.receipt.approval_revision
            || current.status.is_terminal()
        {
            return Err(failure("local recovery binding changed"));
        }
        let cycles = self.owner.cycles.lock().unwrap_or_else(|p| p.into_inner());
        if cycles.len() != 1
            || self
                .token
                .as_ref()
                .is_none_or(|token| !cycles.contains(token))
        {
            return Err(failure("exclusive recovery owner is no longer current"));
        }
        let mut approval = current.clone();
        approval.revision = self.receipt.approval_revision;
        approval.status = ManagedSyncStatus::Approved;
        Ok(ManagedSyncRecoveryBinding {
            approval,
            provider_instance: service.managed_runtime.instance.clone(),
            receipt: self.receipt.clone(),
        })
    }
    /// Actual local recovery closure only; synchronization conflicts/errors are
    /// separate job outcomes. No upload or general data method exists here.
    pub async fn finish(mut self, local_cleanup: Result<(), String>) -> Result<(), Box<Response>> {
        local_cleanup.map_err(|error| rejected("managed_cleanup_pending", &error))?;
        let service = self.runtime.managed_cleanup_service()?.clone();
        // Do not acquire the controls mutex: Stop holds it while awaiting this
        // exact recovery token. The state transaction remains the CAS boundary.
        let mut state = service.state.lock().await;
        let current = managed_sync::lookup_record(
            &state,
            &self.expected.app_id,
            &self.expected.operation_id,
        )?;
        if current.intent != self.expected.intent
            || current.attachment_id != self.expected.attachment_id
            || current.selected_mode != self.expected.selected_mode
            || current.revision < self.expected.revision
            || current.status.is_terminal()
        {
            return Err(failure("attachment changed during local recovery"));
        }
        let cycles = self.owner.cycles.lock().unwrap_or_else(|p| p.into_inner());
        if cycles.len() != 1
            || self
                .token
                .as_ref()
                .is_none_or(|token| !cycles.contains(token))
            || !self.owner.tasks.is_finished()
        {
            return Err(failure("recovery ownership changed"));
        }
        drop(cycles);
        self.owner.require_no_unknown_debt()?;
        discard_owned_preparations(&service, &self.expected, &self.receipt)
            .map_err(|error| rejected("managed_cleanup_pending", &error))?;
        ensure_bundle_intents_settled(&service, &self.expected)
            .map_err(|error| rejected("managed_cleanup_pending", &error))?;
        remove_cycle_receipt(&service, &mut state, &self.receipt)?;
        self.owner
            .debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&format!("journal:{}", self.receipt.nonce));
        self.owner
            .debt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&format!("cycle:{}", self.receipt.nonce));
        drop(state);
        self.release();
        Ok(())
    }
    fn release(&mut self) {
        if let Some(token) = self.token.take() {
            self.owner
                .cycles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&token);
            self.owner.cycle_changed.notify_waiters();
        }
    }
}
impl Drop for ManagedSyncRecovery {
    fn drop(&mut self) {
        if self.token.is_some() {
            self.owner.cycle_debt(
                &self.receipt.nonce,
                "local recovery owner disappeared before acknowledgement".into(),
            );
            self.release();
        }
    }
}

#[cfg(test)]
#[path = "managed_sync_runtime_tests.rs"]
mod tests;

pub(super) fn valid_intent_provenance(intent: &FileMutationIntent) -> bool {
    intent.managed_cycle.as_ref().is_none_or(|receipt| {
        receipt.app_id == intent.resource.key.app_id
            && receipt.operation_id.is_valid()
            && valid_hex32(&receipt.nonce)
            && valid_hex32(&receipt.provider_instance)
            && valid_hex32(&receipt.attachment_id)
            && receipt.approval_revision > 0
            && receipt.account.len() == 64
            && receipt
                .account
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn discard_owned_preparations(
    service: &CenteralService,
    expected: &ManagedSyncRequestRecord,
    receipt: &ManagedSyncCycleReceipt,
) -> Result<(), String> {
    let directory = managed_preparation_dir(&service.base_path);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("inspect owned managed preparations: {error}")),
    };
    let mut count = 0;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or("managed preparation filename is not UTF8")?;
        if name.starts_with('.') && name.ends_with(".tmp") {
            continue;
        }
        count += 1;
        if count > MAX_FILE_MUTATION_INTENTS
            || !entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_file()
        {
            return Err("managed preparation directory is malformed or over capacity".into());
        }
        let (handle, intent) = load_file_mutation_intent(entry.path(), service.state_key.as_ref())?;
        if intent.managed_cycle.as_ref() == Some(receipt) {
            if !expected.intent.expected_bundle.contains(&intent.resource) {
                return Err("owned preparation resource differs from approved bundle".into());
            }
            let admitted = file_mutation_intent_dir(&service.base_path).join(entry.file_name());
            if admitted.try_exists().map_err(|error| error.to_string())? {
                return Err("both prepared and admitted managed journal entries exist".into());
            }
            clear_file_mutation_intent(&handle)?;
        }
    }
    Ok(())
}

fn validate_receipt_request(
    state: &ServiceState,
    receipt: &ManagedSyncCycleReceipt,
) -> Result<(), Box<Response>> {
    let record = managed_sync::lookup_record(state, &receipt.app_id, &receipt.operation_id)?;
    if state.local_public_key != receipt.account
        || record.intent.expected_account != receipt.account
        || record.attachment_id.as_ref() != Some(&receipt.attachment_id)
        || record.revision < receipt.approval_revision
    {
        return Err(failure(
            "cycle receipt no longer matches its retained request",
        ));
    }
    Ok(())
}
