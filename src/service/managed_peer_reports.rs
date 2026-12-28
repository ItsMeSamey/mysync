//! Explicit authenticated peer observations of local managed-folder runs.
//! No polling, data operation, resource grant, remote-applied frontier or IPC API.
use super::*;
use centeral_sdk::folder_run::{
    CompletedFolderView, FolderActionCounts, FolderRunBundle, NativeFolderBinding,
    NativeFolderExecution,
};
use centeral_sdk::managed_sync::ManagedSyncMode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

const MAX_PENDING: usize = 64;
const MAX_NATIVE_REPORT_REFERENCES: usize = 1024;
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REPORTED_AGE_MS: u64 = u32::MAX as u64;

pub(super) fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bundle {
    app_id: String,
    set_id: String,
    public_keys: [String; 3],
}
impl From<&FolderRunBundle> for Bundle {
    fn from(value: &FolderRunBundle) -> Self {
        Self {
            app_id: value.app_id().into(),
            set_id: value.set_id().into(),
            public_keys: value.public_keys().clone(),
        }
    }
}
impl Bundle {
    fn resources(&self, state: &ServiceState) -> Option<([ResourceRecord; 3], FolderRunBundle)> {
        if !validate_app_id(&self.app_id)
            || !lower_hex(&self.set_id, 32)
            || !self.public_keys.iter().all(|key| lower_hex(key, 64))
            || !state.apps.iter().any(|app| app.id == self.app_id)
        {
            return None;
        }
        let mut resources = Vec::with_capacity(3);
        for (index, role) in ["files", "manifest", "entries"].into_iter().enumerate() {
            let id = format!("sync/{}/{role}", self.set_id);
            let mut matches = state.resources.iter().filter(|resource| {
                resource.key.app_id == self.app_id && resource.key.resource_id == id
            });
            let resource = matches.next()?;
            if matches.next().is_some()
                || resource.public_key != self.public_keys[index]
                || state.pending_resource_deletions.contains(&resource.key)
                || !resource_access::current_access(state, resource).can_read
            {
                return None;
            }
            resources.push(resource.clone());
        }
        let bundle = FolderRunBundle::from_resources(&self.app_id, &self.set_id, &resources)?;
        Some((resources.try_into().ok()?, bundle))
    }
}
fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    nonce: String,
    bundle: Bundle,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    nonce: String,
    bundle: Bundle,
    status: WireStatus,
    #[serde(skip)]
    completed_view: Option<WireCompletedView>,
    #[serde(skip)]
    version: Version,
    #[serde(skip)]
    action_counts: Option<FolderActionCounts>,
    #[serde(skip)]
    unavailable_reason: Option<CompletedFolderUnavailableReason>,
}
// Separate negotiated frame: the original strict V1 payload remains byte-identical.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplyV2 {
    nonce: String,
    bundle: Bundle,
    status: WireStatus,
    completed_view: Option<WireCompletedView>,
    unavailable_reason: Option<CompletedFolderUnavailableReason>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCompletedView {
    schema: u32,
    mode: ManagedSyncMode,
    checkpoint: [u8; 32],
    logical_entries: u64,
}
impl WireCompletedView {
    fn from_query(query: &super::ManagedLocalRunStatus) -> Option<Self> {
        let super::ManagedLocalRunStatus::Current {
            observation: super::ManagedLocalRunObservation::LocalCompleted(value),
            ..
        } = query
        else {
            return None;
        };
        Some(Self {
            schema: 1,
            mode: value.mode,
            checkpoint: value.checkpoint,
            logical_entries: value.logical_entries,
        })
    }
    fn into_view(self, bundle: FolderRunBundle) -> CompletedFolderView {
        CompletedFolderView {
            bundle,
            schema: self.schema,
            mode: self.mode,
            checkpoint: self.checkpoint,
            logical_entries: self.logical_entries,
        }
    }
}
impl ReplyV2 {
    fn valid(&self) -> bool {
        self.status.valid()
            && match (&self.status, &self.completed_view, &self.unavailable_reason) {
                (WireStatus::Completed { .. }, Some(view), None) => view.schema == 1,
                (WireStatus::Running { .. }, None, None) => true,
                (WireStatus::Unavailable, None, Some(_)) => true,
                _ => false,
            }
    }
    fn into_reply(self) -> Reply {
        Reply {
            nonce: self.nonce,
            bundle: self.bundle,
            status: self.status,
            completed_view: self.completed_view,
            version: Version::Checkpoint,
            action_counts: None,
            unavailable_reason: self.unavailable_reason,
        }
    }
}

/// The on-wire envelope is negotiated per authenticated connection generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Version {
    Unsupported,
    #[default]
    Run,
    Checkpoint,
    Actions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActionReply {
    report: ReplyV2,
    action_counts: Option<FolderActionCounts>,
}

impl ActionReply {
    fn into_reply(self) -> Option<Reply> {
        if !self.report.valid() {
            return None;
        }
        if let Some(counts) = &self.action_counts
            && (!matches!(self.report.status, WireStatus::Running { .. })
                || counts.handled > counts.planned)
        {
            return None;
        }
        let mut reply = self.report.into_reply();
        reply.version = Version::Actions;
        reply.action_counts = self.action_counts;
        Some(reply)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum WireStatus {
    Unavailable,
    Running {
        reported_age_ms: u64,
    },
    Completed {
        reported_age_ms: u64,
        uploaded: u64,
        downloaded: u64,
        deleted_local: u64,
        deleted_remote: u64,
        conflicts: u64,
        preserved_local: u64,
    },
}
impl WireStatus {
    fn from_query(query: &folder_run_status::Query) -> Self {
        use folder_run_status::{Observation, Query};
        let Query::Current {
            observation,
            receipt_age,
            ..
        } = query
        else {
            return Self::Unavailable;
        };
        let Ok(age) = u64::try_from(receipt_age.as_millis()) else {
            return Self::Unavailable;
        };
        if age > MAX_REPORTED_AGE_MS {
            return Self::Unavailable;
        }
        match observation {
            Observation::Running => Self::Running {
                reported_age_ms: age,
            },
            Observation::LocalCompleted(report) => Self::Completed {
                reported_age_ms: age,
                uploaded: report.uploaded,
                downloaded: report.downloaded,
                deleted_local: report.deleted_local,
                deleted_remote: report.deleted_remote,
                conflicts: report.conflicts,
                preserved_local: report.preserved_local,
            },
            _ => Self::Unavailable,
        }
    }
    fn into_peer_status(self, query_elapsed: Duration) -> PeerManagedRunStatus {
        if !self.valid() {
            return PeerManagedRunStatus::Unavailable;
        }
        match self {
            Self::Unavailable => PeerManagedRunStatus::Unavailable,
            Self::Running { reported_age_ms } => PeerManagedRunStatus::ReportedRunning {
                age_at_peer_snapshot: Duration::from_millis(reported_age_ms),
                query_elapsed,
            },
            Self::Completed {
                reported_age_ms,
                uploaded,
                downloaded,
                deleted_local,
                deleted_remote,
                conflicts,
                preserved_local,
            } => PeerManagedRunStatus::ReportedCompleted {
                age_at_peer_snapshot: Duration::from_millis(reported_age_ms),
                query_elapsed,
                uploaded,
                downloaded,
                deleted_local,
                deleted_remote,
                conflicts,
                preserved_local,
            },
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Unavailable => true,
            Self::Running { reported_age_ms }
            | Self::Completed {
                reported_age_ms, ..
            } => *reported_age_ms <= MAX_REPORTED_AGE_MS,
        }
    }
}

/// One explicitly selected, observed transport. Names and connectivity alone
/// are not authority; the query rechecks this exact binding before admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerManagedRunTarget {
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
}

/// Authenticated attribution of a remote statement, not remote filesystem proof.
#[derive(Clone, Debug)]
pub struct PeerManagedRunReport {
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
    pub bundle: FolderRunBundle,
    pub status: PeerManagedRunStatus,
    pub completed_view: Option<CompletedFolderView>,
    pub action_counts: Option<FolderActionCounts>,
    pub unavailable_reason: Option<CompletedFolderUnavailableReason>,
    /// Separate monotonic timings: a fresh reply does not make the run fresh.
    pub query_started: Instant,
    pub received: Instant,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerManagedRunStatus {
    Unavailable,
    ReportedRunning {
        age_at_peer_snapshot: Duration,
        query_elapsed: Duration,
    },
    ReportedCompleted {
        age_at_peer_snapshot: Duration,
        query_elapsed: Duration,
        uploaded: u64,
        downloaded: u64,
        deleted_local: u64,
        deleted_remote: u64,
        conflicts: u64,
        preserved_local: u64,
    },
}
#[derive(Clone, Debug)]
pub struct CompletedFolderReport {
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
    pub bundle: FolderRunBundle,
    pub status: CompletedFolderStatus,
    pub query_started: Instant,
    pub received: Instant,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletedFolderStatus {
    Unavailable {
        reason: CompletedFolderUnavailableReason,
    },
    ReportedRunning {
        age_at_peer_snapshot: Duration,
        query_elapsed: Duration,
    },
    ReportedCompleted {
        view: CompletedFolderView,
        age_at_peer_snapshot: Duration,
        query_elapsed: Duration,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletedFolderUnavailableReason {
    Unknown,
    NativeInventoryUnproven,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerManagedRunUnavailable {
    Unsupported,
    Unavailable,
}

#[derive(Clone)]
struct Authority {
    local_account: String,
    remote_account: String,
    peer: [u8; 32],
    generation: u64,
    bundle: Bundle,
    resources: [ResourceRecord; 3],
}
impl Authority {
    fn capture(
        state: &ServiceState,
        peer: [u8; 32],
        generation: u64,
        remote_account: &str,
        bundle: &Bundle,
    ) -> Option<Self> {
        let (resources, _) = bundle.resources(state)?;
        let value = Self {
            local_account: state.local_public_key.clone(),
            remote_account: remote_account.into(),
            peer,
            generation,
            bundle: bundle.clone(),
            resources,
        };
        value.current(state).then_some(value)
    }
    fn current(&self, state: &ServiceState) -> bool {
        if state.local_public_key != self.local_account
            || validate_public_key(&self.local_account).is_err()
            || validate_public_key(&self.remote_account).is_err()
        {
            return false;
        }
        let Some((resources, _)) = self.bundle.resources(state) else {
            return false;
        };
        if resources != self.resources {
            return false;
        }
        if self.remote_account == self.local_account {
            let device_id = hex::encode(self.peer);
            let mut devices = state.devices.iter().filter(|device| device.id == device_id);
            return devices.next().is_some_and(|device| !device.revoked)
                && devices.next().is_none();
        }
        let mut people = state
            .people
            .iter()
            .filter(|person| person.public_key == self.remote_account);
        if !people
            .next()
            .is_some_and(|person| person.status == ConnectionStatus::Connected)
            || people.next().is_some()
        {
            return false;
        }
        self.resources.iter().all(|resource| {
            state.groups.iter().any(|group| {
                group.resources.contains(&resource.key)
                    && unique_group_member_index(group, &self.remote_account)
                        .ok()
                        .flatten()
                        .is_some()
            })
        })
    }
}

struct Life {
    live: AtomicBool,
    cancelled: Notify,
}
impl Life {
    fn new() -> Self {
        Self {
            live: AtomicBool::new(true),
            cancelled: Notify::new(),
        }
    }
    fn retire(&self) {
        self.live.store(false, Ordering::Release);
        self.cancelled.notify_waiters();
    }
    fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    async fn cancelled(&self) {
        loop {
            let wait = self.cancelled.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            if !self.live() {
                return;
            }
            wait.await;
        }
    }
}
struct NativeReportReference {
    authority: Authority,
    attachment: std::sync::Weak<NativeFolderExecution>,
    retired: watch::Sender<bool>,
}

/// Trusted local UI lifetime for an already-authorized read, without peer I/O.
#[derive(Clone)]
pub struct NativeReportLifetime(Arc<NativeReportReference>);
impl std::fmt::Debug for NativeReportLifetime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeReportLifetime")
            .finish_non_exhaustive()
    }
}
impl NativeReportLifetime {
    pub fn is_live(&self) -> bool {
        !*self.0.retired.borrow()
            && self
                .0
                .attachment
                .upgrade()
                .is_some_and(|owner| !owner.is_retired())
    }

    /// The waiter does not keep the observation registered after the UI drops it.
    pub fn retirement(&self) -> impl Future<Output = bool> + Send + 'static + use<> {
        let mut retired = self.0.retired.subscribe();
        async move { retired.wait_for(|retired| *retired).await.is_ok() }
    }
}

enum Kind {
    Outgoing {
        nonce: String,
        sent: bool,
        version: Version,
        reply: Option<oneshot::Sender<Reply>>,
    },
    Incoming,
}
struct Entry {
    authority: Authority,
    life: Arc<Life>,
    kind: Kind,
}
#[derive(Default)]
struct Pending {
    closed: bool,
    next: u64,
    capabilities: HashMap<[u8; 32], (u64, Version)>,
    entries: HashMap<u64, Entry>,
    native_observations: Vec<std::sync::Weak<NativeReportReference>>,
}
impl Pending {
    fn retire_observations(&mut self, still_current: impl Fn(&NativeReportReference) -> bool) {
        self.native_observations.retain(|observation| {
            let Some(observation) = observation.upgrade() else {
                return false;
            };
            let keep = still_current(&observation);
            if !keep {
                observation.retired.send_replace(true);
            }
            keep
        });
    }

    fn accept_reply(
        &mut self,
        state: &ServiceState,
        peer: [u8; 32],
        generation: u64,
        account: &str,
        reply: Reply,
    ) -> bool {
        if self.closed || !lower_hex(&reply.nonce, 32) || !reply.status.valid() {
            return false;
        }
        for entry in self.entries.values_mut() {
            if entry.authority.peer != peer
                || entry.authority.generation != generation
                || entry.authority.remote_account != account
                || entry.authority.bundle != reply.bundle
                || !entry.life.live()
                || !entry.authority.current(state)
            {
                continue;
            }
            let Kind::Outgoing {
                nonce,
                sent: true,
                version,
                reply: destination,
            } = &mut entry.kind
            else {
                continue;
            };
            if nonce != &reply.nonce || *version != reply.version {
                continue;
            }
            return destination
                .take()
                .is_some_and(|destination| destination.send(reply).is_ok());
        }
        false
    }
}
#[derive(Default)]
pub(super) struct Runtime(std::sync::Mutex<Pending>);
struct Owner {
    runtime: Arc<Runtime>,
    id: u64,
    life: Arc<Life>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.runtime.0.lock()
            && let Some(entry) = pending.entries.remove(&self.id)
        {
            entry.life.retire();
        }
        self.life.retire();
    }
}
impl Runtime {
    pub(super) fn forget_authenticated_peer(&self, peer: [u8; 32]) {
        let Ok(mut pending) = self.0.lock() else {
            return;
        };
        pending.capabilities.remove(&peer);
        pending.retire_observations(|observation| observation.authority.peer != peer);
        pending.entries.retain(|_, entry| {
            let keep = entry.authority.peer != peer;
            if !keep {
                entry.life.retire();
            }
            keep
        });
    }
    #[cfg(test)]
    fn negotiated(&self, peer: [u8; 32], generation: u64) -> Option<bool> {
        self.version(peer, generation)
            .map(|version| version >= Version::Run)
    }
    #[cfg(test)]
    pub(super) fn hello(&self, peer: [u8; 32], generation: u64, supported: bool) {
        self.hello_versions(peer, generation, supported, false, false);
    }
    pub(super) fn hello_versions(
        &self,
        peer: [u8; 32],
        generation: u64,
        supported: bool,
        checkpoint: bool,
        actions: bool,
    ) {
        let version = if !supported {
            Version::Unsupported
        } else if !checkpoint {
            Version::Run
        } else if !actions {
            Version::Checkpoint
        } else {
            Version::Actions
        };
        let Ok(mut pending) = self.0.lock() else {
            return;
        };
        if pending.closed
            || pending
                .capabilities
                .get(&peer)
                .is_some_and(|(old, _)| *old > generation)
        {
            return;
        }
        if pending.capabilities.get(&peer) != Some(&(generation, version)) {
            pending.retire_observations(|observation| observation.authority.peer != peer);
            pending.entries.retain(|_, entry| {
                let keep = entry.authority.peer != peer;
                if !keep {
                    entry.life.retire();
                }
                keep
            });
        }
        pending.capabilities.insert(peer, (generation, version));
    }
    pub(super) fn disconnect(&self, peer: [u8; 32], generation: u64) {
        let Ok(mut pending) = self.0.lock() else {
            return;
        };
        if pending
            .capabilities
            .get(&peer)
            .is_some_and(|(current, _)| *current == generation)
        {
            pending.capabilities.remove(&peer);
        }
        pending.retire_observations(|observation| {
            observation.authority.peer != peer || observation.authority.generation != generation
        });
        pending.entries.retain(|_, entry| {
            let keep = entry.authority.peer != peer || entry.authority.generation != generation;
            if !keep {
                entry.life.retire();
            }
            keep
        });
    }
    pub(super) fn revalidate(&self, state: &ServiceState) {
        let Ok(mut pending) = self.0.lock() else {
            return;
        };
        pending.retire_observations(|observation| {
            observation
                .attachment
                .upgrade()
                .is_some_and(|owner| !owner.is_retired())
                && observation.authority.current(state)
        });
        pending.entries.retain(|_, entry| {
            let keep = entry.life.live() && entry.authority.current(state);
            if !keep {
                entry.life.retire();
            }
            keep
        });
    }
    pub(super) fn reset(&self, close: bool) {
        let Ok(mut pending) = self.0.lock() else {
            return;
        };
        pending.retire_observations(|_| false);
        for (_, entry) in pending.entries.drain() {
            entry.life.retire();
        }
        pending.capabilities.clear();
        pending.closed |= close;
    }
    pub(super) fn retire_native_observations(&self, attachment: &Arc<NativeFolderExecution>) {
        if let Ok(mut pending) = self.0.lock() {
            let attachment = Arc::downgrade(attachment);
            pending.retire_observations(|observation| !observation.attachment.ptr_eq(&attachment));
        }
    }

    fn observe_native(
        &self,
        authority: Authority,
        attachment: &Arc<NativeFolderExecution>,
    ) -> Option<NativeReportLifetime> {
        let mut pending = self.0.lock().ok()?;
        pending
            .native_observations
            .retain(|reference| reference.strong_count() != 0);
        if pending.closed
            || attachment.is_retired()
            || pending.native_observations.len() >= MAX_NATIVE_REPORT_REFERENCES
        {
            return None;
        }
        let observation = Arc::new(NativeReportReference {
            authority,
            attachment: Arc::downgrade(attachment),
            retired: watch::channel(false).0,
        });
        pending
            .native_observations
            .push(Arc::downgrade(&observation));
        Some(NativeReportLifetime(observation))
    }

    #[cfg(test)]
    fn admit(self: &Arc<Self>, authority: Authority, kind: Kind) -> Option<Owner> {
        self.admit_version(authority, kind, Version::Run)
    }
    fn version(&self, peer: [u8; 32], generation: u64) -> Option<Version> {
        let pending = self.0.lock().ok()?;
        if pending.closed {
            return None;
        }
        pending
            .capabilities
            .get(&peer)
            .filter(|(current, _)| *current == generation)
            .map(|(_, version)| *version)
    }
    fn admit_version(
        self: &Arc<Self>,
        authority: Authority,
        kind: Kind,
        version: Version,
    ) -> Option<Owner> {
        let mut pending = self.0.lock().ok()?;
        if pending.closed
            || pending.entries.len() >= MAX_PENDING
            || !pending
                .capabilities
                .get(&authority.peer)
                .is_some_and(|(generation, offered)| {
                    *generation == authority.generation && *offered >= version
                })
        {
            return None;
        }
        let id = pending.next.checked_add(1)?;
        pending.next = id;
        let life = Arc::new(Life::new());
        pending.entries.insert(
            id,
            Entry {
                authority,
                life: life.clone(),
                kind,
            },
        );
        Some(Owner {
            runtime: self.clone(),
            id,
            life,
        })
    }
}

impl CenteralService {
    // Mapping removal and token invalidation share the write guard, including
    // same-generation duplicate Connected and account/device teardown paths.
    pub(super) fn forget_peer_account_mapping(&self, peer: [u8; 32]) {
        let _ = self.take_peer_account_mapping(peer);
    }
    pub(super) fn take_peer_account_mapping(&self, peer: [u8; 32]) -> Option<String> {
        let mut accounts = self
            .peer_accounts
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let account = accounts.remove(&peer);
        self.managed_peer_reports.forget_authenticated_peer(peer);
        drop(accounts);
        #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
        self.android_upload_discovery.forget_peer(peer);
        #[cfg(all(feature = "mesh-core", any(target_os = "android", all(test, target_os = "linux"))))]
        if let Some(host)=self.android_upload_host.lock().ok().and_then(|host|host.clone()){host.forget_peer(peer);}
        account
    }
    pub(super) fn forget_account_transport_mappings(&self, account: &str) {
        let mut accounts = self
            .peer_accounts
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut removed=Vec::new();
        accounts.retain(|peer, mapped| {
            if mapped != account {return true;}
            self.managed_peer_reports.forget_authenticated_peer(*peer);
            removed.push(*peer);
            false
        });
        drop(accounts);
        #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
        for peer in &removed{self.android_upload_discovery.forget_peer(*peer);}
        #[cfg(all(feature = "mesh-core", any(target_os = "android", all(test, target_os = "linux"))))]
        if let Some(host)=self.android_upload_host.lock().ok().and_then(|host|host.clone()){for peer in removed{host.forget_peer(peer);}}

    }
    async fn managed_report_state_before(
        &self,
        deadline: tokio::time::Instant,
    ) -> Option<tokio::sync::MutexGuard<'_, ServiceState>> {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let state = tokio::time::timeout_at(deadline, self.state.lock())
            .await
            .ok()?;
        (tokio::time::Instant::now() < deadline).then_some(state)
    }

    pub(super) async fn scoped_completed_run_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
        scope: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        self.peer_folder_run_report_guarded(target, bundle, Version::Checkpoint, Some(scope))
            .await
    }
    pub(super) async fn scoped_progress_run_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
        scope: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        self.peer_folder_run_report_guarded(target, bundle, Version::Actions, Some(scope))
            .await
    }
    pub(super) async fn completed_view_targets(
        &self,
        bundle: &FolderRunBundle,
    ) -> Vec<centeral_sdk::native_folder_session::NativeFolderPeerTarget> {
        let Some(network) = &self.network else {
            return Vec::new();
        };
        let state = self.state.lock().await;
        let Ok(accounts) = self.peer_accounts.read() else {
            return Vec::new();
        };
        let wire = Bundle::from(bundle);
        let mut targets = Vec::new();
        for (peer, account) in accounts.iter() {
            let Some(generation) = network.connection_generation(peer) else {
                continue;
            };
            if Authority::capture(&state, *peer, generation, account, &wire).is_none() {
                continue;
            }
            if targets.len() == 64 {
                return Vec::new();
            }
            targets.push(
                centeral_sdk::native_folder_session::NativeFolderPeerTarget {
                    account_public_key: account.clone(),
                    device_id: hex::encode(peer),
                    generation,
                },
            );
        }
        targets.sort_by(|a, b| {
            (&a.account_public_key, &a.device_id).cmp(&(&b.account_public_key, &b.device_id))
        });
        targets
    }
    pub(super) async fn observe_native_report(
        &self,
        binding: &NativeFolderBinding,
        target: &centeral_sdk::native_folder_session::NativeFolderPeerTarget,
    ) -> Option<NativeReportLifetime> {
        let state = self.state.lock().await;
        let attachment = self
            .managed_runtime
            .reports
            .lock()
            .ok()?
            .native_report_attachment(&state, binding)?;
        self.with_completed_authority(&state, target, &binding.bundle, |authority| {
            self.managed_peer_reports
                .observe_native(authority, &attachment)
        })
        .flatten()
    }

    pub(super) fn with_completed_target<T>(
        &self,
        state: &ServiceState,
        target: &centeral_sdk::native_folder_session::NativeFolderPeerTarget,
        bundle: &FolderRunBundle,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        self.with_completed_authority(state, target, bundle, |_| commit())
    }

    fn with_completed_authority<T>(
        &self,
        state: &ServiceState,
        target: &centeral_sdk::native_folder_session::NativeFolderPeerTarget,
        bundle: &FolderRunBundle,
        commit: impl FnOnce(Authority) -> T,
    ) -> Option<T> {
        let network = self.network.as_ref()?;
        let peer = decode_public_key(&target.device_id).ok()?;
        let accounts = self.peer_accounts.read().ok()?;
        let account = accounts.get(&peer)?;
        if account != &target.account_public_key
            || !network.is_current_generation(&peer, target.generation)
        {
            return None;
        }
        let authority = Authority::capture(
            state,
            peer,
            target.generation,
            account,
            &Bundle::from(bundle),
        )?;
        Some(commit(authority))
    }

    /// Trusted native Provider query only; no IPC request or integration grant.
    /// Dropping this future cancels its single owned nonce. No retries or polling.
    pub async fn peer_managed_run_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        self.peer_folder_run_report(target, bundle, Version::Run)
            .await
    }
    pub async fn peer_completed_run_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        self.peer_folder_run_report(target, bundle, Version::Checkpoint)
            .await
    }
    pub async fn peer_completed_folder_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
    ) -> Result<CompletedFolderReport, PeerManagedRunUnavailable> {
        let report = self
            .peer_folder_run_report(target, bundle, Version::Checkpoint)
            .await?;
        let status = match (report.status, report.completed_view) {
            (
                PeerManagedRunStatus::ReportedRunning {
                    age_at_peer_snapshot,
                    query_elapsed,
                },
                None,
            ) => CompletedFolderStatus::ReportedRunning {
                age_at_peer_snapshot,
                query_elapsed,
            },
            (
                PeerManagedRunStatus::ReportedCompleted {
                    age_at_peer_snapshot,
                    query_elapsed,
                    ..
                },
                Some(view),
            ) => CompletedFolderStatus::ReportedCompleted {
                view,
                age_at_peer_snapshot,
                query_elapsed,
            },
            _ => CompletedFolderStatus::Unavailable {
                reason: report
                    .unavailable_reason
                    .unwrap_or(CompletedFolderUnavailableReason::Unknown),
            },
        };
        Ok(CompletedFolderReport {
            account_public_key: report.account_public_key,
            device_id: report.device_id,
            generation: report.generation,
            bundle: report.bundle,
            status,
            query_started: report.query_started,
            received: report.received,
        })
    }
    async fn peer_folder_run_report(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
        version: Version,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        self.peer_folder_run_report_guarded(target, bundle, version, None)
            .await
    }
    async fn peer_folder_run_report_guarded(
        &self,
        target: PeerManagedRunTarget,
        bundle: FolderRunBundle,
        version: Version,
        scope: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<PeerManagedRunReport, PeerManagedRunUnavailable> {
        use PeerManagedRunUnavailable::{Unavailable, Unsupported};
        let deadline = tokio::time::Instant::now() + QUERY_TIMEOUT;
        let started = Instant::now();
        if self.local_package_principal.is_some()
            || self.managed_execution.is_some()
            || scope.as_ref().is_some_and(|current| !current())
        {
            return Err(Unavailable);
        }
        if !lower_hex(&target.account_public_key, 64) || !lower_hex(&target.device_id, 64) {
            return Err(Unavailable);
        }
        let peer = decode_public_key(&target.device_id).map_err(|_| Unavailable)?;
        let generation = target.generation;
        let network = self.network.as_ref().ok_or(Unavailable)?;
        if network.connection_generation(&peer) != Some(generation) {
            return Err(Unavailable);
        }
        let nonce = new_id();
        let wire = Bundle::from(&bundle);
        let (tx, rx) = oneshot::channel();
        let (owner, version) = {
            let state = self
                .managed_report_state_before(deadline)
                .await
                .ok_or(Unavailable)?;
            let accounts = self.peer_accounts.read().map_err(|_| Unavailable)?;
            let account = accounts.get(&peer).ok_or(Unavailable)?;
            if account != &target.account_public_key
                || !network.is_current_generation(&peer, generation)
                || scope.as_ref().is_some_and(|current| !current())
            {
                return Err(Unavailable);
            }
            let authority =
                Authority::capture(&state, peer, generation, account, &wire).ok_or(Unavailable)?;
            // Unsupported describes only this still-authorized selected target,
            // never a replacement account that happens to use the same peer key.
            let offered = self
                .managed_peer_reports
                .version(peer, generation)
                .ok_or(Unavailable)?;
            // An older peer still answers the existing completed-view query without action counts.
            let version = if version == Version::Actions && offered == Version::Checkpoint {
                offered
            } else {
                version
            };
            if offered < version {
                return Err(Unsupported);
            }
            let owner = self
                .managed_peer_reports
                .admit_version(
                    authority,
                    Kind::Outgoing {
                        nonce: nonce.clone(),
                        sent: false,
                        version,
                        reply: Some(tx),
                    },
                    version,
                )
                .ok_or(Unavailable)?;
            (owner, version)
        };
        let life = owner.life.clone();
        let _generation_watch = network
            .watch_connection_generation(peer, generation, move || life.retire())
            .map_err(|_| Unavailable)?;
        let work = async {
            let request = Request {
                nonce,
                bundle: wire.clone(),
            };
            let request = if version == Version::Actions {
                PeerFrame::FolderActionReportQueryV1 { request }
            } else if version == Version::Checkpoint {
                PeerFrame::CompletedFolderViewQueryV1 { request }
            } else {
                PeerFrame::ManagedFolderRunQueryV1 { request }
            };
            let (bytes, _serialization) = self
                .serialize_peer_value(&request, "managed report frame exceeds limit")
                .await
                .map_err(|_| Unavailable)?;
            let reserved = network
                .reserve_shared(peer, Some(generation), bytes)
                .await
                .map_err(|_| Unavailable)?;
            let sent = {
                let state = self
                    .managed_report_state_before(deadline)
                    .await
                    .ok_or(Unavailable)?;
                let accounts = self.peer_accounts.read().map_err(|_| Unavailable)?;
                let mut pending = self
                    .managed_peer_reports
                    .0
                    .lock()
                    .map_err(|_| Unavailable)?;
                let entry = pending.entries.get_mut(&owner.id).ok_or(Unavailable)?;
                if !entry.life.live()
                    || !entry.authority.current(&state)
                    || scope.as_ref().is_some_and(|current| !current())
                    || accounts.get(&peer) != Some(&entry.authority.remote_account)
                {
                    return Err(Unavailable);
                }
                let Kind::Outgoing { sent, .. } = &mut entry.kind else {
                    return Err(Unavailable);
                };
                let frame = reserved.commit().map_err(|_| Unavailable)?;
                *sent = true;
                frame
            };
            sent.wait().await.map_err(|_| Unavailable)?;
            let reply = rx.await.map_err(|_| Unavailable)?;
            let received = Instant::now();
            let account = {
                let state = self
                    .managed_report_state_before(deadline)
                    .await
                    .ok_or(Unavailable)?;
                let accounts = self.peer_accounts.read().map_err(|_| Unavailable)?;
                let pending = self
                    .managed_peer_reports
                    .0
                    .lock()
                    .map_err(|_| Unavailable)?;
                let entry = pending.entries.get(&owner.id).ok_or(Unavailable)?;
                if !entry.life.live()
                    || !entry.authority.current(&state)
                    || scope.as_ref().is_some_and(|current| !current())
                    || accounts.get(&peer) != Some(&entry.authority.remote_account)
                    || !network.is_current_generation(&peer, generation)
                {
                    return Err(Unavailable);
                }
                entry.authority.remote_account.clone()
            };
            let elapsed = received.saturating_duration_since(started);
            let completed_view = reply
                .completed_view
                .map(|value| value.into_view(bundle.clone()));
            let status = reply.status.into_peer_status(elapsed);
            Ok(PeerManagedRunReport {
                account_public_key: account,
                device_id: hex::encode(peer),
                generation,
                bundle,
                status,
                completed_view,
                action_counts: reply.action_counts,
                unavailable_reason: reply.unavailable_reason,
                query_started: started,
                received,
            })
        };
        tokio::select! {
            _ = owner.life.cancelled() => Err(Unavailable),
            value = tokio::time::timeout_at(deadline, work) => value.unwrap_or(Err(Unavailable)),
        }
    }

    pub(super) async fn receive_managed_run_query(&self, peer: [u8; 32], request: Request) {
        self.receive_folder_run_query(peer, request, Version::Run)
            .await;
    }
    pub(super) async fn receive_completed_view_query(&self, peer: [u8; 32], request: Request) {
        self.receive_folder_run_query(peer, request, Version::Checkpoint)
            .await;
    }
    pub(super) async fn receive_folder_action_query(&self, peer: [u8; 32], request: Request) {
        self.receive_folder_run_query(peer, request, Version::Actions)
            .await;
    }
    async fn receive_folder_run_query(&self, peer: [u8; 32], request: Request, version: Version) {
        let deadline = tokio::time::Instant::now() + QUERY_TIMEOUT;
        if !lower_hex(&request.nonce, 32) {
            return;
        }
        let Some(generation) = self.tcp_v2_current_event_generation(peer) else {
            return;
        };
        let Some(network) = &self.network else {
            return;
        };
        let admitted = {
            let Some(state) = self.managed_report_state_before(deadline).await else {
                return;
            };
            let Ok(accounts) = self.peer_accounts.read() else {
                return;
            };
            let Some(account) = accounts.get(&peer) else {
                return;
            };
            let Some(authority) =
                Authority::capture(&state, peer, generation, account, &request.bundle)
            else {
                return;
            };
            let Some((resources, bundle)) = request.bundle.resources(&state) else {
                return;
            };
            let Some(sample) = self.sample_managed_folder_report(&state, &bundle, &resources)
            else {
                return;
            };
            let Some(owner) =
                self.managed_peer_reports
                    .admit_version(authority, Kind::Incoming, version)
            else {
                return;
            };
            (owner, sample)
        };
        let (owner, sample) = admitted;
        let life = owner.life.clone();
        let Ok(_generation_watch) =
            network.watch_connection_generation(peer, generation, move || life.retire())
        else {
            return;
        };
        let work = async {
            let status = WireStatus::from_query(sample.query());
            let reply = if version >= Version::Checkpoint {
                let completed_view = matches!(&status, WireStatus::Completed { .. })
                    .then(|| WireCompletedView::from_query(sample.query()))
                    .flatten();
                let unavailable_reason = matches!(&status, WireStatus::Unavailable).then_some(
                    if sample.inventory_unproven() {
                        CompletedFolderUnavailableReason::NativeInventoryUnproven
                    } else {
                        CompletedFolderUnavailableReason::Unknown
                    },
                );
                let report = ReplyV2 {
                    nonce: request.nonce,
                    bundle: request.bundle,
                    status,
                    completed_view,
                    unavailable_reason,
                };
                if version == Version::Actions {
                    let action_counts = if matches!(report.status, WireStatus::Running { .. }) {
                        sample.action_counts()
                    } else {
                        None
                    };
                    PeerFrame::FolderActionReportReplyV1 {
                        reply: ActionReply {
                            report,
                            action_counts,
                        },
                    }
                } else {
                    PeerFrame::CompletedFolderViewReplyV1 { reply: report }
                }
            } else {
                PeerFrame::ManagedFolderRunReplyV1 {
                    reply: Reply {
                        nonce: request.nonce,
                        bundle: request.bundle,
                        status,
                        completed_view: None,
                        version: Version::Run,
                        action_counts: None,
                        unavailable_reason: None,
                    },
                }
            };
            let (bytes, _serialization) = self
                .serialize_peer_value(&reply, "managed report frame exceeds limit")
                .await
                .ok()?;
            let reserved = network
                .reserve_shared(peer, Some(generation), bytes)
                .await
                .ok()?;
            let sent = {
                let state = self.managed_report_state_before(deadline).await?;
                let accounts = self.peer_accounts.read().ok()?;
                let pending = self.managed_peer_reports.0.lock().ok()?;
                let entry = pending.entries.get(&owner.id)?;
                if !entry.life.live()
                    || !entry.authority.current(&state)
                    || accounts.get(&peer) != Some(&entry.authority.remote_account)
                {
                    return None;
                }
                self.with_current_managed_folder_report(&state, &sample, |_| reserved.commit().ok())
                    .flatten()?
            };
            sent.wait().await.ok()
        };
        tokio::select! {
            _ = owner.life.cancelled() => {},
            _ = tokio::time::timeout_at(deadline, work) => {},
        }
    }

    pub(super) async fn receive_folder_action_reply(&self, peer: [u8; 32], reply: ActionReply) {
        if let Some(reply) = reply.into_reply() {
            self.receive_managed_run_reply(peer, reply).await;
        }
    }
    pub(super) async fn receive_completed_view_reply(&self, peer: [u8; 32], reply: ReplyV2) {
        if !reply.valid() {
            return;
        }
        self.receive_managed_run_reply(peer, reply.into_reply())
            .await;
    }

    pub(super) async fn receive_managed_run_reply(&self, peer: [u8; 32], reply: Reply) {
        if !lower_hex(&reply.nonce, 32) || !reply.status.valid() {
            return;
        }
        let Some(generation) = self.tcp_v2_current_event_generation(peer) else {
            return;
        };
        let Some(state) = self
            .managed_report_state_before(tokio::time::Instant::now() + QUERY_TIMEOUT)
            .await
        else {
            return;
        };
        let Ok(accounts) = self.peer_accounts.read() else {
            return;
        };
        let Some(account) = accounts.get(&peer) else {
            return;
        };
        let Ok(mut pending) = self.managed_peer_reports.0.lock() else {
            return;
        };
        pending.accept_reply(&state, peer, generation, account, reply);
    }
}

#[cfg(test)]
#[path = "managed_peer_reports_tests.rs"]
mod tests;
