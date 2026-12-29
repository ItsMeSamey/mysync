//! Actual retained native execution connection, not an SDK status publisher.
//! Transport owns this object; EOF/error/cancellation drops it and retires all
//! attachment controllers. Every data request uses the original scoped service.
use super::*;
use centeral_sdk::folder_run::{NativeFolderBinding, NativeFolderExecution, NativeFolderRun};
use centeral_sdk::native_folder_session::{
    MAX_NATIVE_FOLDER_ATTACHMENTS, NativeCompletedCheck, NativeCompletedPeerState,
    NativeFolderPeerTarget, NativeFolderSessionCommand as Command, NativeFolderSessionContext,
    NativeFolderSessionHandler, NativeFolderSessionReply as Reply,
};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

#[derive(Clone)]
pub(super) struct RequestOwner {
    owner: std::sync::Weak<NativeFolderExecution>,
    run_id: u64,
}
impl RequestOwner {
    pub(super) fn current(&self, state: &ServiceState) -> bool {
        self.owner.upgrade().is_some_and(|owner| {
            super::managed_run_reports::native_current(state, &owner)
                && owner.snapshot().is_some_and(|snapshot| {
                    snapshot.run_id == self.run_id
                        && matches!(
                            snapshot.observation,
                            centeral_sdk::folder_run::NativeFolderObservation::Running
                        )
                })
        })
    }
}
struct ResourceAdmission {
    state: Arc<tokio::sync::Mutex<ServiceState>>,
    native: RequestOwner,
    expected: Vec<(centeral_sdk::protocol::ResourceRecord, std::path::PathBuf)>,
}
impl crate::backend::admission::Admission for ResourceAdmission {
    fn admit<'a>(
        &'a self,
        dispatch: &'a crate::backend::admission::Dispatch,
    ) -> crate::backend::admission::AdmissionFuture<'a> {
        Box::pin(async move {
            let state = self.state.clone().lock_owned().await;
            if !self.native.current(&state) {
                return Err("original native run changed before storage commitment".into());
            }
            let Some((expected, _)) = self
                .expected
                .iter()
                .find(|(_, path)| path == &dispatch.path)
            else {
                return Err("native run reached storage outside its exact bundle".into());
            };
            if !state.resources.iter().any(|record| record == expected) {
                return Err("native resource identity changed before commitment".into());
            }
            Ok(Box::new(state) as crate::backend::admission::AdmissionGuard)
        })
    }
}
struct Attachment {
    owner: Arc<NativeFolderExecution>,
    run: Option<NativeFolderRun>,
}
pub(super) trait PackageDispatch: Send + Sync {
    fn current(&self) -> bool;
    fn validate<'a>(
        &'a self,
        binding: &'a NativeFolderBinding,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
    fn request(
        &self,
        request: Request,
        native: RequestOwner,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + '_>>;
}
pub(super) struct Session {
    service: CenteralService,
    app: String,
    context: NativeFolderSessionContext,
    attachments: BTreeMap<String, Attachment>,
    package: Option<Arc<dyn PackageDispatch>>,
    closed: bool,
    action_counts: bool,
    action_checks: bool,
    fence: Arc<SessionFence>,
}
struct SessionFence {
    runtime: Arc<super::managed_sync_runtime::ManagedRuntime>,
    peer_reports: Arc<super::managed_peer_reports::Runtime>,
    owners: std::sync::Mutex<Vec<std::sync::Weak<NativeFolderExecution>>>,
    closed: std::sync::atomic::AtomicBool,
}
impl SessionFence {
    fn retire(&self) {
        if self.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let owners: Vec<_> = self
            .owners
            .lock()
            .map(|owners| owners.iter().filter_map(std::sync::Weak::upgrade).collect())
            .unwrap_or_default();
        if let Ok(mut reports) = self.runtime.reports.lock() {
            for owner in owners {
                let active = owner.retire();
                self.peer_reports.retire_native_observations(&owner);
                if active {
                    let binding = owner.binding();
                    reports.note_untracked(
                        binding.bundle.app_id(),
                        &format!("sync/{}/files", binding.bundle.set_id()),
                    );
                }
            }
        } else {
            for owner in owners {
                owner.retire();
                self.peer_reports.retire_native_observations(&owner);
            }
        }
    }
    fn add(&self, owner: &Arc<NativeFolderExecution>) -> bool {
        let Ok(mut owners) = self.owners.lock() else {
            owner.retire();
            return false;
        };
        owners.push(Arc::downgrade(owner));
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            owner.retire();
            return false;
        }
        true
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.retire_all();
    }
}
impl CenteralService {
    pub(super) async fn open_native_execution_session(
        &self,
        app: &str,
        context: NativeFolderSessionContext,
    ) -> centeral_sdk::Result<Box<dyn NativeFolderSessionHandler>> {
        self.open_native_execution_session_with_package(app, context, None)
            .await
    }
    pub(super) async fn open_native_execution_session_with_package(
        &self,
        app: &str,
        context: NativeFolderSessionContext,
        package: Option<Arc<dyn PackageDispatch>>,
    ) -> centeral_sdk::Result<Box<dyn NativeFolderSessionHandler>> {
        if self.managed_execution.is_some()
            || self.local_package_cleanup
            || self.local_package_principal.is_some()
        {
            return Err(centeral_sdk::Error::Protocol(
                "native execution session unavailable".into(),
            ));
        }
        let state = self.state.lock().await;
        if state.local_public_key != context.account_public_key
            || self.managed_runtime.instance != context.provider_instance
            || self
                .managed_runtime
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
            || !state.apps.iter().any(|record| record.id == app)
        {
            return Err(centeral_sdk::Error::Protocol(
                "native execution session identity changed".into(),
            ));
        }
        // A package-bound service remains package-bound: all ordinary request
        // authorization is re-used below. Opening adds no grant or app authority.
        drop(state);
        let fence = Arc::new(SessionFence {
            runtime: self.managed_runtime.clone(),
            peer_reports: self.managed_peer_reports.clone(),
            owners: Default::default(),
            closed: false.into(),
        });
        Ok(Box::new(Session {
            service: self.clone(),
            app: app.into(),
            context,
            attachments: BTreeMap::new(),
            package,
            closed: false,
            action_counts: false,
            action_checks: false,
            fence,
        }))
    }
}
impl Session {
    fn retire_all(&mut self) {
        self.fence.retire();
        self.closed = true;
    }
    fn refused(&mut self, code: &str, message: &str) -> Reply {
        self.retire_all();
        Reply::retired(rejected(code, message))
    }
    async fn current(&self) -> bool {
        let state = self.service.state.lock().await;
        !self.closed
            && !self.fence.closed.load(std::sync::atomic::Ordering::Acquire)
            && self
                .package
                .as_ref()
                .is_none_or(|package| package.current())
            && state.local_public_key == self.context.account_public_key
            && self.service.managed_runtime.instance == self.context.provider_instance
            && !self
                .service
                .managed_runtime
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
    }
    async fn attach(&mut self, binding: NativeFolderBinding) -> Response {
        if binding.bundle.app_id() != self.app
            || binding.account_public_key != self.context.account_public_key
            || binding.provider_instance != self.context.provider_instance
            || binding.attachment_incarnation.is_empty()
            || binding.attachment_incarnation.len() > 128
            || self
                .attachments
                .contains_key(&binding.attachment_incarnation)
        {
            return rejected(
                "native_attachment",
                "native attachment identity is not new and exact",
            );
        }
        if self.attachments.len() >= MAX_NATIVE_FOLDER_ATTACHMENTS {
            return rejected(
                "native_folder_capacity",
                "native observation attachment capacity reached before Begin",
            );
        }
        if let Some(package) = &self.package
            && !package.validate(&binding).await
        {
            return rejected("native_scope", "package grant does not admit exact bundle");
        }
        let owner = NativeFolderExecution::new(binding.clone());
        let state = self.service.state.lock().await;
        let Ok(_enrollment) = self.service.managed_runtime.enrollment.lock() else {
            return rejected("native_owner", "native inventory unavailable");
        };
        if self
            .service
            .managed_runtime
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return rejected("native_owner", "Provider retired");
        }
        let Ok(mut reports) = self.service.managed_runtime.reports.lock() else {
            return rejected("native_owner", "native inventory unavailable");
        };
        let package = self.package.as_ref().map(Arc::downgrade);
        let fence = Arc::downgrade(&self.fence);
        let live: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            fence
                .upgrade()
                .is_some_and(|fence| !fence.closed.load(std::sync::atomic::Ordering::Acquire))
                && package.as_ref().is_none_or(|package| {
                    package.upgrade().is_some_and(|package| package.current())
                })
        });
        if !reports.native_capacity() {
            return rejected(
                "native_folder_capacity",
                "native observation capacity reached before Begin",
            );
        }
        if !reports.enroll_native_session(&state, &owner, live) {
            return rejected("native_owner", "native bundle unavailable");
        }
        drop(reports);
        drop(_enrollment);
        drop(state);
        if !self.fence.add(&owner) {
            return rejected(
                "native_owner",
                "native session retired during attachment admission",
            );
        }
        self.attachments.insert(
            binding.attachment_incarnation,
            Attachment { owner, run: None },
        );
        Response::Applied
    }
}
impl NativeFolderSessionHandler for Session {
    fn enable_action_counts(&mut self) -> bool {
        self.action_counts = self.package.is_none();
        self.action_counts
    }
    fn enable_action_checks(&mut self) -> bool {
        self.action_checks = !self.fence.closed.load(std::sync::atomic::Ordering::Acquire)
            && self
                .package
                .as_ref()
                .is_none_or(|package| package.current());
        self.action_checks
    }
    fn retirement_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let fence = self.fence.clone();
        Some(Arc::new(move || fence.retire()))
    }
    fn dispatch(&mut self, command: Command) -> Pin<Box<dyn Future<Output = Reply> + Send + '_>> {
        Box::pin(async move {
            if !self.current().await {
                return self.refused("native_owner", "original Provider unavailable");
            }
            let with_actions = matches!(
                command,
                Command::BeginWithActions { .. } | Command::CheckWithActions { .. }
            );
            match command {
                Command::BeginWithActions { .. } if !self.action_counts => {
                    return self.refused(
                        "native_scope",
                        "native action publishing was not negotiated",
                    );
                }
                Command::CheckWithActions { .. } if !self.action_counts && !self.action_checks => {
                    return self
                        .refused("native_scope", "native action reports were not negotiated");
                }
                _ => (),
            }
            let response = match command {
                Command::Attach { binding } => {
                    let response = self.attach(binding).await;
                    if matches!(&response, Response::Error { code, .. } if code == "native_folder_capacity")
                    {
                        return Reply::continuing(response);
                    }
                    if matches!(response, Response::Error { .. }) {
                        self.retire_all();
                        return Reply::retired(response);
                    }
                    response
                }
                Command::Begin {
                    attachment_incarnation,
                }
                | Command::BeginWithActions {
                    attachment_incarnation,
                } => {
                    let Some(entry) = self.attachments.get(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    if entry.run.is_some() {
                        return self.refused("native_busy", "original run remains active");
                    }
                    let owner = entry.owner.clone();
                    if let Some(package) = &self.package
                        && !package.validate(owner.binding()).await
                    {
                        return self.refused("native_scope", "original package grant changed");
                    }
                    let state = self.service.state.lock().await;
                    let current = super::managed_run_reports::native_current(&state, &owner);
                    let run = if current { owner.begin() } else { None };
                    drop(state);
                    let Some(run) = run else {
                        return self.refused("native_owner", "native owner retired or busy");
                    };
                    let response = if with_actions {
                        Response::NativeFolderActionKey(run.issue_action_key())
                    } else {
                        Response::Applied
                    };
                    self.attachments
                        .get_mut(&attachment_incarnation)
                        .expect("original attachment retained")
                        .run = Some(run);
                    response
                }
                Command::Request {
                    attachment_incarnation,
                    request,
                } => {
                    let Some(entry) = self.attachments.get(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    if entry.run.is_none()
                        || entry.owner.is_retired()
                        || !allowed_request(entry.owner.binding(), &request)
                    {
                        return self.refused(
                            "native_scope",
                            "request is outside the actual admitted folder run",
                        );
                    }
                    let owner = entry.owner.clone();
                    let state = self.service.state.lock().await;
                    let current = super::managed_run_reports::native_current(&state, &owner);
                    let snapshot = owner.snapshot();
                    let expected = state
                        .resources
                        .iter()
                        .filter(|record| {
                            record.key.app_id == owner.binding().bundle.app_id()
                                && ["files", "manifest", "entries"].iter().any(|role| {
                                    record.key.resource_id
                                        == format!(
                                            "sync/{}/{role}",
                                            owner.binding().bundle.set_id()
                                        )
                                })
                        })
                        .map(|record| (record.clone(), self.service.resource_path(&record.key)))
                        .collect();
                    drop(state);
                    let Some(snapshot) = snapshot.filter(|_| current) else {
                        return self.refused("native_scope", "current folder authority changed");
                    };
                    let native = RequestOwner {
                        owner: Arc::downgrade(&owner),
                        run_id: snapshot.run_id,
                    };
                    if let Some(package) = &self.package {
                        package.request(*request, native).await
                    } else {
                        let mut scoped = self.service.clone();
                        scoped.native_execution_request = Some(native.clone());
                        scoped.backends =
                            scoped.backends.with_admission(Arc::new(ResourceAdmission {
                                state: scoped.state.clone(),
                                native,
                                expected,
                            }));
                        Handler::handle(&scoped, &self.app, *request).await
                    }
                    // Ordinary data Error remains an engine result; only existing
                    // actual engine finalization decides whether it recovered.
                }
                Command::Complete {
                    attachment_incarnation,
                    completion,
                } => {
                    let Some(entry) = self.attachments.get_mut(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    let Some(run) = entry.run.take() else {
                        return self.refused("native_run", "no original active run");
                    };
                    let state = self.service.state.lock().await;
                    let current = super::managed_run_reports::native_current(&state, &entry.owner)
                        && self
                            .package
                            .as_ref()
                            .is_none_or(|package| package.current());
                    let requested = completion.is_some();
                    // Publication shares the exact state boundary, with no await
                    // between authority validation and the controller transition.
                    let accepted = run.complete(if current { completion } else { None });
                    drop(state);
                    if !current || (requested && !accepted) {
                        return self.refused("native_run", "completion binding changed");
                    }
                    Response::Applied
                }
                Command::Retire {
                    attachment_incarnation,
                } => {
                    let Some(entry) = self.attachments.get(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    if !entry.owner.is_joined() {
                        return self.refused(
                            "native_run",
                            "active run retirement has unknown worker closure",
                        );
                    }
                    let entry = self
                        .attachments
                        .remove(&attachment_incarnation)
                        .expect("checked original attachment");
                    entry.owner.retire();
                    self.fence
                        .peer_reports
                        .retire_native_observations(&entry.owner);
                    Response::Applied
                }
                Command::Targets {
                    attachment_incarnation,
                } => {
                    let Some(entry) = self.attachments.get(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    let binding = entry.owner.binding().clone();
                    if let Some(package) = &self.package
                        && !package.validate(&binding).await
                    {
                        return self.refused("native_scope", "original package grant changed");
                    }
                    let targets = self.service.completed_view_targets(&binding.bundle).await;
                    if !self.current().await {
                        return self.refused("native_scope", "original target scope changed");
                    }
                    Response::NativeFolderTargets(targets)
                }
                Command::Check {
                    attachment_incarnation,
                    target,
                }
                | Command::CheckWithActions {
                    attachment_incarnation,
                    target,
                } => {
                    let Some(entry) = self.attachments.get(&attachment_incarnation) else {
                        return self.refused("native_attachment", "attachment unavailable");
                    };
                    let owner = entry.owner.clone();
                    let binding = owner.binding().clone();
                    if let Some(package) = &self.package
                        && !package.validate(&binding).await
                    {
                        return self.refused("native_scope", "original package grant changed");
                    }
                    self.check(attachment_incarnation, target, owner, with_actions)
                        .await
                }
                Command::Close => {
                    self.retire_all();
                    return Reply::retired(Response::Applied);
                }
            };
            Reply::continuing(response)
        })
    }
}
impl Session {
    async fn check(
        &self,
        attachment: String,
        target: NativeFolderPeerTarget,
        owner: Arc<NativeFolderExecution>,
        with_actions: bool,
    ) -> Response {
        use centeral_sdk::folder_run::CompletedFolderView;
        let binding = owner.binding();
        let started = std::time::Instant::now();
        let before = {
            let state = self.service.state.lock().await;
            let records: Vec<_> = state
                .resources
                .iter()
                .filter(|record| {
                    record.key.app_id == binding.bundle.app_id()
                        && ["files", "manifest", "entries"].iter().any(|role| {
                            record.key.resource_id
                                == format!("sync/{}/{role}", binding.bundle.set_id())
                        })
                })
                .cloned()
                .collect();
            let resources: Option<[centeral_sdk::protocol::ResourceRecord; 3]> =
                records.try_into().ok();
            resources.and_then(|resources| {
                self.service
                    .sample_managed_folder_report(&state, &binding.bundle, &resources)
            })
        };
        let package = self.package.clone();
        let fence = self.fence.clone();
        let scope: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            !fence.closed.load(std::sync::atomic::Ordering::Acquire)
                && package.as_ref().is_none_or(|package| package.current())
        });
        let peer_target = super::PeerManagedRunTarget {
            account_public_key: target.account_public_key.clone(),
            device_id: target.device_id.clone(),
            generation: target.generation,
        };
        let report = if with_actions {
            self.service
                .scoped_progress_run_report(peer_target, binding.bundle.clone(), scope.clone())
                .await
        } else {
            self.service
                .scoped_completed_run_report(peer_target, binding.bundle.clone(), scope.clone())
                .await
        };
        let state = self.service.state.lock().await;
        let current = scope()
            && super::managed_run_reports::native_current(&state, &owner)
            && state.local_public_key == self.context.account_public_key;
        let local_query = if current {
            before.as_ref().and_then(|before| {
                self.service
                    .with_completed_target(&state, &target, &binding.bundle, || {
                        self.service
                            .with_current_managed_folder_report(&state, before, |query| query)
                    })
                    .flatten()
            })
        } else {
            None
        };
        let local = match local_query.as_ref() {
            Some(super::ManagedLocalRunStatus::Current {
                observation: super::ManagedLocalRunObservation::LocalCompleted(value),
                receipt_age,
                ..
            }) => Some((
                CompletedFolderView::from(value.as_ref()),
                millis(*receipt_age),
            )),
            _ => None,
        };
        let action_counts = report.as_ref().ok().and_then(|report| report.action_counts);
        let peer = if local_query.is_none() {
            NativeCompletedPeerState::Unavailable {
                reason: "owner_changed".into(),
            }
        } else {
            match report {
                Ok(report) => match (report.status, report.completed_view) {
                    (
                        super::PeerManagedRunStatus::ReportedCompleted {
                            age_at_peer_snapshot,
                            ..
                        },
                        Some(view),
                    ) => NativeCompletedPeerState::Completed {
                        view,
                        peer_age_ms: millis(age_at_peer_snapshot),
                    },
                    (
                        super::PeerManagedRunStatus::ReportedRunning {
                            age_at_peer_snapshot,
                            ..
                        },
                        None,
                    ) => NativeCompletedPeerState::Running {
                        peer_age_ms: millis(age_at_peer_snapshot),
                    },
                    _ => NativeCompletedPeerState::Unavailable {
                        reason: match report.unavailable_reason {
                            Some(
                                super::CompletedFolderUnavailableReason::NativeInventoryUnproven,
                            ) => "native_inventory_unproven",
                            _ => "unavailable",
                        }
                        .into(),
                    },
                },
                Err(super::PeerManagedRunUnavailable::Unsupported) => {
                    NativeCompletedPeerState::Unavailable {
                        reason: "unsupported".into(),
                    }
                }
                Err(_) => NativeCompletedPeerState::Unavailable {
                    reason: "unavailable".into(),
                },
            }
        };
        // Both sides are constructed within the same final Provider state check.
        // No async work or replacement owner can be silently adopted here.
        let action_counts = if matches!(peer, NativeCompletedPeerState::Running { .. }) {
            action_counts
        } else {
            None
        };
        let report = NativeCompletedCheck {
            attachment_incarnation: attachment,
            bundle: binding.bundle.clone(),
            target,
            local_age_ms: local.as_ref().map(|(_, age)| *age),
            local: local.map(|(view, _)| view),
            peer,
            query_elapsed_ms: millis(started.elapsed()),
        };
        if with_actions {
            Response::NativeFolderActionCheck(
                centeral_sdk::native_folder_session::NativeFolderActionCheck {
                    report,
                    action_counts,
                },
            )
        } else {
            Response::NativeFolderCheck(report)
        }
    }
}

fn millis(value: std::time::Duration) -> u64 {
    value.as_millis().min(u64::MAX as u128) as u64
}

/// Only existing folder engine data operations; no arbitrary Provider requests.
fn allowed_request(binding: &NativeFolderBinding, request: &Request) -> bool {
    let Some((resource, write)) = data_resource(request) else {
        return false;
    };
    let prefix = format!("sync/{}/", binding.bundle.set_id());
    let role = resource.strip_prefix(&prefix);
    let correct_role = match request {
        Request::FileGet { .. }
        | Request::FileGetRange { .. }
        | Request::FileList { .. }
        | Request::FilePut { .. }
        | Request::FileDelete { .. } => role == Some("files"),
        Request::KvGet { .. }
        | Request::KvGetRange { .. }
        | Request::KvGetSnapshotRange { .. }
        | Request::KvPut { .. }
        | Request::KvDelete { .. } => role == Some("manifest"),
        Request::LogRead { .. } | Request::LogAppend { .. } => role == Some("entries"),
        _ => false,
    };
    correct_role
        && (!write || binding.mode != centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly)
}
pub(super) fn data_resource(request: &Request) -> Option<(&str, bool)> {
    match request {
        Request::FileGet { resource_id, .. }
        | Request::FileGetRange { resource_id, .. }
        | Request::FileList { resource_id, .. }
        | Request::KvGet { resource_id, .. }
        | Request::KvGetRange { resource_id, .. }
        | Request::KvGetSnapshotRange { resource_id, .. }
        | Request::LogRead { resource_id, .. } => Some((resource_id, false)),
        Request::FilePut { resource_id, .. }
        | Request::FileDelete { resource_id, .. }
        | Request::KvPut { resource_id, .. }
        | Request::KvDelete { resource_id, .. }
        | Request::LogAppend { resource_id, .. } => Some((resource_id, true)),
        Request::KvGetSnapshotRangeIfCurrent { expected, .. } | Request::KvGetSnapshotIfCurrent { expected, .. } => {
            Some((&expected.resource.key.resource_id, false))
        }
        Request::KvMutateIfCurrent { expected, .. } => {
            Some((&expected.resource.key.resource_id, true))
        }
        _ => None,
    }
}
