//! Reusable synchronization engine for CenteralSync desktop and mobile clients.

#![forbid(unsafe_code)]

mod application_scope;
mod applied;
pub use application_scope::{ApplicationAvailableSet, ApplicationDiscovery, ApplicationScope};
#[cfg(test)]
mod application_scope_integration_tests;
mod completed_run;
pub use completed_run::SyncRunResult;
mod config_wire;
mod sync_access;
mod sync_bundle_journal;
mod sync_creation;
mod sync_mode;
mod sync_sharing;
use sync_access::{ensure_sync_bundle, inspect_sync_bundle, require_configured_group_shares};
pub use sync_creation::PendingSyncCreation;
pub use sync_mode::SyncMode;
use sync_mode::plan_manifests;
pub use sync_sharing::{SyncSharingDescription, SyncSharingReview};
#[cfg(test)]
mod applied_integration_tests;
#[cfg(test)]
mod bundle_creation_integration_tests;
#[cfg(test)]
mod file_verification_tests;
#[cfg(test)]
mod metadata_normalization_tests;
#[cfg(test)]
mod mode_integration_tests;
mod recase;
#[cfg(test)]
mod receive_only_integration_tests;
#[cfg(test)]
mod selected_folder_tests;
#[cfg(test)]
mod staged_creation_integration_tests;
mod storage;
mod unicode17_lowercase;

use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::Dir;
use centeral_sdk::Client;
use centeral_sdk::folder_run::{FolderActionCounts, NativeFolderActionPublisher};
use centeral_sdk::native_folder_session::NativeFolderSession;
use centeral_sdk::protocol::GroupRecord;
#[cfg(test)]
use centeral_sdk::protocol::ResourceKind;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeralsync";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeralsync.qa";
#[cfg(not(feature = "qa-app-id"))]
pub const APP_DISPLAY_NAME: &str = "CenteralSync";
#[cfg(feature = "qa-app-id")]
pub const APP_DISPLAY_NAME: &str = "CenteralSync QA";
const MANIFEST_KEY: &str = "manifest";
const MAX_ENTRY_RECORD_BYTES: usize = 16 * 1024;
const REMOTE_LOG_READ_BATCH: u32 = 8;
const REMOTE_LOG_READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
// Keep metadata pages and read buffers within the shared Android transport limit.
const CHUNK_SIZE: usize = 32 * 1024;
// Desktop IPC supports the existing 512 KiB immutable-object format. Fewer
// FilePut calls avoid repeating a durable Provider registry transaction for
// every 32 KiB. Android writes 32 KiB objects to fit its Binder JSON limit;
// both readers accept both layouts, including previously published objects.
const FILE_CHUNK_SIZE: usize = 512 * 1024;
const LEGACY_CHUNK_SIZE: u64 = 512 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Centeral is not running or this device is not signed in")]
    CenteralUnavailable,
    #[error("Centeral rejected the operation: {0}")]
    Centeral(String),
    #[error("Centeral request failed: I/O error: {0}")]
    CenteralRequestIo(#[source] std::io::Error),
    #[error(
        "The folder lists {path}, but its contents aren't available on this device. Sync again later."
    )]
    FolderContentUnavailable { path: String },
    #[error("Folder name is too long. Shorten it and try again.")]
    SyncNameTooLong,
    #[error("The chosen folder is unavailable. Restore it and retry, or choose another folder.")]
    ChosenFolderUnavailable,
    #[error("sync space does not exist: {0}")]
    UnknownSet(String),
    #[error("Confirm the account for this folder before syncing")]
    UnconfirmedAccount,
    #[error(
        "This folder belongs to Centeral account {expected}; the current account is {actual}. Return to its account before syncing."
    )]
    AccountMismatch { expected: String, actual: String },
    #[error("{mode} sync paused at '{path}': review local and remote changes before continuing.")]
    SyncModeConflict { mode: SyncMode, path: String },
    #[error("Review sharing for group {group_id} before syncing this folder.")]
    SharingReviewRequired { group_id: String },
    #[error("unsafe relative path received: {0}")]
    UnsafePath(String),
    #[error(
        "This file or folder name is too long to sync across devices: {path}. Shorten the name on the device where it was created, then retry."
    )]
    NameTooLong { path: String, component: String },
    #[error("{message}; prior contents retained at {location} for review and restoration")]
    Preserved { message: String, location: String },
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Cannot {operation} '{path}': {source}")]
    ScanIo {
        operation: &'static str,
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid synchronization state: {0}")]
    State(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Whether this account's group membership supports sharing a new sync space.
pub fn can_share_new_space(group: &GroupRecord, account_id: &str) -> bool {
    let mut members = group
        .members
        .iter()
        .filter(|member| member.public_key.eq_ignore_ascii_case(account_id));
    members.next().is_some_and(|member| member.role.can_admin()) && members.next().is_none()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub content_hash: String,
    pub size: u64,
    pub modified_ms: u64,
    pub deleted: bool,
    pub origin: String,
    #[serde(default = "one_chunk")]
    pub chunks: u32,
    /// Absent for legacy path-addressed objects. New objects are immutable and
    /// include their chunk size so desktop and Android uploads cannot collide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_key: Option<String>,
}

fn one_chunk() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSet {
    pub id: String,
    pub name: String,
    pub local_root: PathBuf,
    /// Absent in older or offline-created attachments; never inferred during sync.
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: SyncMode,
    /// Only explicit new-space creation may create missing resource identities.
    #[serde(default)]
    pub resource_creation_pending: bool,
    #[serde(default)]
    pub last_sync_ms: Option<u64>,
    #[serde(default)]
    pub preserved_copies: Vec<String>,
}

impl SyncSet {
    /// Whether both snapshots describe the same attachment configuration.
    /// Successful sync and recovery may update progress or preservation records
    /// without changing this configuration. Callers must keep the latest records.
    pub fn same_attachment_configuration(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.local_root == other.local_root
            && self.account_id == other.account_id
            && self.group_ids == other.group_ids
            && self.enabled == other.enabled
            && self.mode == other.mode
    }

    /// Sharing retains every configuration field and creation-state fence.
    /// Sync timestamps and preserved-copy records describe completed work, not access.
    pub fn same_sharing_configuration(&self, other: &Self) -> bool {
        self.same_attachment_configuration(other)
            && self.resource_creation_pending == other.resource_creation_pending
    }
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableSet {
    pub id: String,
    pub name: String,
    pub account_id: String,
    /// Current bundle access observation, never authority to attach or publish.
    pub can_write: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct SyncDiscovery {
    pub account_id: String,
    pub groups: Vec<GroupRecord>,
    pub available: Vec<AvailableSet>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub uploaded: usize,
    pub downloaded: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts: usize,
    pub preserved_local: Vec<String>,
}

impl SyncReport {
    pub fn changed(&self) -> usize {
        self.uploaded + self.downloaded + self.deleted_local + self.deleted_remote
    }
}

/// Work observed in this local run, not remote convergence or network bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
    Preparing,
    CheckingChanges,
    Scanning,
    Comparing,
    Uploading,
    Downloading,
    Applying,
    Finalizing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncProgress {
    pub phase: SyncPhase,
    /// Successful payload transfers and local removals only. Remote tombstone
    /// publication, verification and durable bookkeeping remain Finalizing.
    pub completed_changes: usize,
    /// Known only after this run's concrete plan has passed validation.
    pub planned_changes: Option<usize>,
}

/// Direction of payload movement observed by this local sync engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncFileDirection {
    Upload,
    Download,
}

/// A sampled payload observation, not verification, publication or convergence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncFileProgress {
    pub relative_path: std::sync::Arc<str>,
    pub direction: SyncFileDirection,
    pub observed_bytes: u64,
    pub expected_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncObservation {
    pub progress: SyncProgress,
    pub file: Option<SyncFileProgress>,
}

enum SyncObserver<'a> {
    Legacy(&'a mut (dyn FnMut(SyncProgress) + Send)),
    Files(&'a mut (dyn FnMut(SyncObservation) + Send)),
}
struct RunObservation<'a> {
    observer: Option<SyncObserver<'a>>,
    current: SyncProgress,
    file: Option<SyncFileProgress>,
    published_bytes: u64,
    rich_phase: Option<SyncPhase>,
    action_publisher: Option<NativeFolderActionPublisher>,
}
impl<'a> RunObservation<'a> {
    fn new(observer: Option<SyncObserver<'a>>) -> Self {
        let mut value = Self {
            observer,
            current: SyncProgress {
                phase: SyncPhase::Preparing,
                completed_changes: 0,
                planned_changes: None,
            },
            file: None,
            published_bytes: 0,
            rich_phase: None,
            action_publisher: None,
        };
        value.emit();
        value
    }
    fn emit_file(&mut self) {
        if let Some(SyncObserver::Files(observer)) = &mut self.observer {
            let mut progress = self.current;
            if let Some(phase) = self.rich_phase {
                progress.phase = phase;
            }
            observer(SyncObservation {
                progress,
                file: self.file.clone(),
            });
        }
    }
    fn emit(&mut self) {
        if let Some(SyncObserver::Legacy(observer)) = &mut self.observer {
            observer(self.current);
        }
        self.emit_file();
    }
    fn phase(&mut self, phase: SyncPhase) {
        let rich_changed = self.rich_phase.take().is_some();
        if self.current.phase != phase {
            self.current.phase = phase;
            self.emit();
        } else if rich_changed {
            self.emit_file();
        }
    }
    fn start_file(&mut self, path: &str, direction: SyncFileDirection, expected_size: u64) {
        if matches!(self.observer, Some(SyncObserver::Files(_))) {
            self.file = Some(SyncFileProgress {
                relative_path: path.into(),
                direction,
                observed_bytes: 0,
                expected_size,
            });
            self.published_bytes = 0;
            self.emit_file();
        }
    }
    fn transferred(&mut self, bytes: u64) {
        if let Some(file) = &mut self.file {
            file.observed_bytes += bytes;
            if file.observed_bytes.saturating_sub(self.published_bytes) >= 256 * 1024
                || file.observed_bytes == file.expected_size
            {
                self.published_bytes = file.observed_bytes;
                self.emit_file();
            }
        }
    }
    fn clear_file(&mut self) {
        if self.file.take().is_some() {
            self.emit_file();
        }
    }
    fn applying_file(&mut self) {
        // Legacy callbacks retain their original phases and event count.
        // Rich consumers no longer show full payload bytes during verification.
        if matches!(self.observer, Some(SyncObserver::Files(_))) {
            self.file = None;
            self.rich_phase = Some(SyncPhase::Applying);
            self.emit_file();
        }
    }
    fn planned(&mut self, actions: &[Action]) {
        self.current.planned_changes = Some(
            actions
                .iter()
                .filter(|action| {
                    matches!(
                        action,
                        Action::Upload(_) | Action::Download(..) | Action::DeleteLocal(_)
                    )
                })
                .count(),
        );
        self.publish_action_counts();
        self.emit();
    }
    fn handled(&mut self) {
        if self
            .current
            .planned_changes
            .is_some_and(|total| self.current.completed_changes < total)
        {
            self.current.completed_changes += 1;
            self.publish_action_counts();
            self.emit();
        }
    }
    fn publish_action_counts(&mut self) {
        let Some(publisher) = &self.action_publisher else {
            return;
        };
        let Some(planned) = self
            .current
            .planned_changes
            .and_then(|total| u32::try_from(total).ok())
        else {
            return;
        };
        let Ok(handled) = u32::try_from(self.current.completed_changes) else {
            return;
        };
        if !publisher.publish(FolderActionCounts { handled, planned }) {
            self.action_publisher = None;
        }
    }
}
impl Drop for RunObservation<'_> {
    fn drop(&mut self) {
        // An error or cancellation removes the live file without claiming success.
        self.clear_file();
    }
}

#[derive(Clone, Debug)]
struct Config {
    device_id: String,
    sets: Vec<SyncSet>,
    // Sticky private-store barrier; old readers expect `sets` to be a Vec.
    sets_version: u8,
    app_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct EntryRecord {
    path: String,
    entry: ManifestEntry,
}

struct LocalAttachment {
    id: String,
    name: String,
    local_root: PathBuf,
    group_ids: Vec<String>,
    account_id: Option<String>,
    mode: SyncMode,
    resource_creation_pending: bool,
}

struct NativeSession {
    session: std::sync::Arc<tokio::sync::Mutex<NativeFolderSession>>,
    attachment: String,
    action_publisher: Option<NativeFolderActionPublisher>,
}

pub struct SyncEngine {
    attachment_roots: storage::DirectoryOpen,
    native_session: Option<NativeSession>,
    managed_binding: Option<managed_existing::ManagedStoreBinding>,
    application: Option<ApplicationScope>,
    config_root: Dir,
    config_path: PathBuf,
    config: Config,
    endpoint_path: Option<PathBuf>,
    provider_endpoint: Option<centeral_sdk::Endpoint>,
}

mod managed_data;
mod managed_existing;
#[cfg(test)]
mod managed_existing_tests;
mod root_proof;
use managed_data::SyncDataClient as _;
pub use managed_data::{DataFuture, ManagedDataTransport};
pub use managed_existing::{
    ManagedExistingEngine, ManagedLocalClosure, ManagedRecoveryAuthority, ManagedRecoveryBinding,
    ManagedRecoveryResult,
};
pub use root_proof::{DirectoryIdentity, RootProof, RootSnapshot};

impl SyncEngine {
    /// Save new attachments only in directories already present, such as a folder
    /// selected in a native picker. This also applies when a failed save is retried.
    pub fn with_existing_attachment_roots(mut self) -> Self {
        self.attachment_roots = storage::DirectoryOpen::Chosen;
        self
    }

    /// The actual retained native controller admits Begin before installing this
    /// transport. Once selected, data errors never fall back to ordinary IPC.
    pub fn set_native_folder_session(
        &mut self,
        session: std::sync::Arc<tokio::sync::Mutex<NativeFolderSession>>,
        attachment_incarnation: String,
    ) {
        self.set_native_folder_session_with_action_publisher(session, attachment_incarnation, None);
    }

    /// Publish local plan/action observations using the original Provider run's
    /// optional publisher. Reporting has no effect on the data transport.
    pub fn set_native_folder_session_with_action_publisher(
        &mut self,
        session: std::sync::Arc<tokio::sync::Mutex<NativeFolderSession>>,
        attachment_incarnation: String,
        action_publisher: Option<NativeFolderActionPublisher>,
    ) {
        self.native_session = Some(NativeSession {
            session,
            attachment: attachment_incarnation,
            action_publisher,
        });
    }
    /// Called before the next independently admitted target, never as recovery
    /// from uncertain data work on an already-begun session.
    pub fn clear_native_folder_session(&mut self) {
        self.native_session = None;
    }

    /// The shared attachment store used by the standalone and embedded clients.
    pub fn default_config_dir() -> PathBuf {
        ProjectDirs::from("com", "SmallThingz", "CenteralSync")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".centeralsync"))
    }

    pub fn open_default() -> Result<Self> {
        Self::open(Self::default_config_dir())
    }

    pub fn open(config_dir: PathBuf) -> Result<Self> {
        Self::open_inner(config_dir, None, None, None)
    }

    /// Opens an engine against an explicit Centeral endpoint, primarily for
    /// embedded clients and end-to-end tests.
    pub fn open_with_endpoint(config_dir: PathBuf, endpoint_path: PathBuf) -> Result<Self> {
        Self::open_inner(config_dir, Some(endpoint_path), None, None)
    }

    /// Opens an embedded client pinned to the owning Provider generation.
    /// It never follows a replacement endpoint file after an account transition.
    pub fn open_with_provider_endpoint(
        config_dir: PathBuf,
        endpoint: centeral_sdk::Endpoint,
    ) -> Result<Self> {
        Self::open_inner(config_dir, None, Some(endpoint), None)
    }

    /// Uses a separate application-owned store. Existing native stores are never
    /// adopted or migrated. The application ID is a cooperative client identity,
    /// not an OS security boundary or a grant of resource access.
    pub fn open_for_application(
        application: ApplicationScope,
        config_dir: PathBuf,
    ) -> Result<Self> {
        Self::open_inner(config_dir, None, None, Some(application))
    }

    pub fn open_for_application_with_endpoint(
        application: ApplicationScope,
        config_dir: PathBuf,
        endpoint_path: PathBuf,
    ) -> Result<Self> {
        Self::open_inner(config_dir, Some(endpoint_path), None, Some(application))
    }

    pub fn open_for_application_with_provider_endpoint(
        application: ApplicationScope,
        config_dir: PathBuf,
        endpoint: centeral_sdk::Endpoint,
    ) -> Result<Self> {
        Self::open_inner(config_dir, None, Some(endpoint), Some(application))
    }

    pub fn application_id(&self) -> &str {
        self.application
            .as_ref()
            .map_or(APP_ID, ApplicationScope::app_id)
    }

    pub fn application_scope(&self) -> Option<&ApplicationScope> {
        self.application.as_ref()
    }

    fn application_display_name(&self) -> &str {
        self.application
            .as_ref()
            .map_or(APP_DISPLAY_NAME, ApplicationScope::display_name)
    }

    fn decode_store_config(&self, bytes: &[u8]) -> Result<Config> {
        match &self.managed_binding {
            Some(binding) => managed_existing::decode_config(bytes, binding),
            None => Ok(serde_json::from_slice(bytes)?),
        }
    }
    fn encode_store_config(&self) -> Result<Vec<u8>> {
        match &self.managed_binding {
            Some(binding) => managed_existing::encode_config(&self.config, binding),
            None => Ok(serde_json::to_vec_pretty(&self.config)?),
        }
    }
    fn config_filename(&self) -> &'static str {
        if self.managed_binding.is_some() {
            managed_existing::CONFIG
        } else {
            "config.json"
        }
    }

    fn check_application_store(&self) -> Result<()> {
        managed_existing::check_store(&self.config_root, self.managed_binding.as_ref())?;
        application_scope::check_marker(&self.config_root, self.application.as_ref())?;
        let bytes = storage::read_optional(&self.config_root, self.config_filename())?
            .ok_or_else(|| Error::Centeral("synchronization configuration disappeared".into()))?;
        let config = self.decode_store_config(&bytes)?;
        validate_config(&config)?;
        application_scope::check_config(&config, self.application.as_ref())
    }

    fn open_inner(
        config_dir: PathBuf,
        endpoint_path: Option<PathBuf>,
        provider_endpoint: Option<centeral_sdk::Endpoint>,
        application: Option<ApplicationScope>,
    ) -> Result<Self> {
        let config_root = storage::directory(&config_dir, true)?;
        managed_existing::check_store(&config_root, None)?;
        let config_path = std::path::absolute(if config_dir.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            config_dir.as_path()
        })?;
        // Preserve the native read-only open path while an existing worker owns
        // operation.lock. Its coherent reload still validates the new boundary.
        if application.is_none() {
            application_scope::check_marker(&config_root, None)?;
            if let Some(bytes) = storage::read_optional(&config_root, "config.json")? {
                let config: Config = serde_json::from_slice(&bytes)?;
                validate_config(&config)?;
                application_scope::check_config(&config, None)?;
                let mut engine = Self {
                    attachment_roots: storage::DirectoryOpen::Create,
                    managed_binding: None,
                    native_session: None,
                    application,
                    config_root,
                    config_path,
                    config,
                    endpoint_path,
                    provider_endpoint,
                };
                engine.reload_config()?;
                return Ok(engine);
            }
        }
        // The same lock used by every engine operation covers both ownership
        // publication and initial config. A partial setup is never relabelled.
        let _lock = storage::lock(&config_root)?;
        managed_existing::check_store(&config_root, None)?;
        application_scope::prepare_store(&config_root, application.as_ref())?;
        let bytes = storage::read_optional(&config_root, "config.json")?;
        let new_store = bytes.is_none();
        let config = if let Some(bytes) = bytes {
            serde_json::from_slice(&bytes)?
        } else {
            if application.is_none() && has_native_recovery_records(&config_root)? {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "config.json is missing while saved synchronization records remain. Restore the original config.json before retrying.",
                )));
            }
            Config {
                device_id: hex::encode(rand::random::<[u8; 16]>()),
                sets: Vec::new(),
                sets_version: if application.is_some() { 2 } else { 1 },
                app_id: application.as_ref().map(|scope| scope.app_id().to_owned()),
            }
        };
        validate_config(&config)?;
        application_scope::check_config(&config, application.as_ref())?;
        let mut engine = Self {
            attachment_roots: storage::DirectoryOpen::Create,
            managed_binding: None,
            native_session: None,
            application,
            config_root,
            config_path,
            config,
            endpoint_path,
            provider_endpoint,
        };
        if new_store {
            engine.persist_config()?;
        }
        engine.reload_config()?;
        Ok(engine)
    }

    pub fn sets(&self) -> &[SyncSet] {
        &self.config.sets
    }

    /// Consumes the engine and returns its current saved sets in store order.
    pub fn into_sets(self) -> Vec<SyncSet> {
        self.config.sets
    }

    /// Saves an offline attachment without an account. Explicit confirmation is
    /// required before synchronization; use add_set_for_account for a captured owner.
    pub fn add_set(
        &mut self,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        self.add_set_with_mode(name, local_root, group_ids, SyncMode::SendReceive)
    }

    pub fn add_set_with_mode(
        &mut self,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        let id = hex::encode(rand::random::<[u8; 16]>());
        self.attach_local(LocalAttachment {
            id,
            name: name.into(),
            local_root,
            group_ids,
            account_id: None,
            mode,
            resource_creation_pending: true,
        })
    }

    /// Saves a local, unconfirmed attachment. This does not authorize Provider use.
    pub fn attach_set(
        &mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        self.attach_set_with_mode(id, name, local_root, group_ids, SyncMode::SendReceive)
    }

    pub fn attach_set_with_mode(
        &mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        if self.application.is_some() {
            return Err(application_scope::scoped_selection_required());
        }
        self.attach_local(LocalAttachment {
            id: id.into(),
            name: name.into(),
            local_root,
            group_ids,
            account_id: None,
            mode,
            resource_creation_pending: false,
        })
    }

    fn attach_local(&mut self, attachment: LocalAttachment) -> Result<SyncSet> {
        let LocalAttachment {
            id,
            name,
            local_root,
            group_ids,
            account_id,
            mode,
            resource_creation_pending,
        } = attachment;
        validate_id(&id)?;
        if mode == SyncMode::ReceiveOnly && resource_creation_pending {
            return Err(Error::Centeral(
                "Receive-only folders must attach an existing sync space.".into(),
            ));
        }
        if let Some(account) = &account_id {
            validate_account(account)?;
        }
        let _lock = self.lock_for_mutation()?;
        self.require_no_staged_creation(&id)?;
        if let Some(existing) = self.config.sets.iter().find(|set| set.id == id) {
            if account_id.is_some()
                && (existing.account_id != account_id
                    || existing.local_root != local_root
                    || existing.mode != mode)
            {
                return Err(Error::Centeral("This sync space is already attached to another folder or account. Review its saved attachment.".into()));
            }
            return Ok(existing.clone());
        }
        if name.trim().len() > 240 {
            return Err(Error::SyncNameTooLong);
        }
        let local_dir = self.attachment_roots.open(&local_root)?;
        self.check_private_storage_overlap(&local_root, &local_dir)?;
        self.check_root_ownership(&local_root, &local_dir, None)?;
        self.check_pending_root_ownership(&local_root, &local_dir, Some(&id))?;
        // No configured set owns this identity. A previous durable detach may
        // have stopped before its metadata cleanup; never inherit an old root's
        // baseline or recovery records. The final clear syncs these removals
        // before the replacement configuration is published.
        let state = self.state_dir()?;
        storage::remove(&state, &format!("{id}.json"))?;
        storage::remove(&state, &format!("recase-{id}.json"))?;
        self.clear_creation_metadata(&id)?;
        sync_bundle_journal::clear(&state, &id)?;
        applied::clear(&state, &id)?;
        let set = SyncSet {
            id,
            name: fallback_name(&name),
            local_root,
            account_id,
            group_ids,
            enabled: true,
            mode,
            resource_creation_pending,
            last_sync_ms: None,
            preserved_copies: Vec::new(),
        };
        if set.account_id.is_none() && set.resource_creation_pending {
            self.record_offline_creation(&set, &local_dir)?;
        }
        if mode != SyncMode::SendReceive {
            self.config.sets_version = 2;
        }
        self.config.sets.push(set.clone());
        self.persist_config()?;
        Ok(set)
    }

    pub async fn add_set_for_account(
        &mut self,
        account_id: &str,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        self.add_set_for_account_with_mode(
            account_id,
            name,
            local_root,
            group_ids,
            SyncMode::SendReceive,
        )
        .await
    }

    pub async fn add_set_for_account_with_mode(
        &mut self,
        account_id: &str,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        if mode == SyncMode::ReceiveOnly {
            return Err(Error::Centeral(
                "Receive-only folders must attach an existing sync space.".into(),
            ));
        }
        self.create_staged_for_account(account_id, name.into(), local_root, group_ids, mode)
            .await
    }

    pub async fn attach_set_for_account(
        &mut self,
        available: &AvailableSet,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        self.attach_set_for_account_with_mode(
            available,
            name,
            local_root,
            group_ids,
            SyncMode::SendReceive,
        )
        .await
    }

    pub async fn attach_set_for_account_with_mode(
        &mut self,
        available: &AvailableSet,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        if self.application.is_some() {
            return Err(application_scope::scoped_selection_required());
        }
        self.attach_staged_for_account(available, name.into(), local_root, group_ids, mode, None)
            .await
    }

    /// Changes local policy only; it never grants resource access or retires retry records.
    pub async fn set_mode_expected(
        &mut self,
        expected: &SyncSet,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        self.set_mode_inner(expected, mode, None).await
    }

    /// Uses a privately retained pinned Provider from the caller's review.
    pub async fn set_mode_expected_with_provider(
        &mut self,
        expected: &SyncSet,
        mode: SyncMode,
        reviewed_provider: &Client,
    ) -> Result<SyncSet> {
        if reviewed_provider.app_id() != self.application_id() {
            return Err(Error::Centeral(
                "The reviewed application changed. Review this folder mode again.".into(),
            ));
        }
        self.set_mode_inner(expected, mode, Some(reviewed_provider))
            .await
    }

    async fn set_mode_inner(
        &mut self,
        expected: &SyncSet,
        mode: SyncMode,
        reviewed_provider: Option<&Client>,
    ) -> Result<SyncSet> {
        validate_id(&expected.id)?;
        let _lock = self.lock_for_mutation()?;
        let index = self
            .config
            .sets
            .iter()
            .position(|set| set.id == expected.id)
            .ok_or_else(|| Error::UnknownSet(expected.id.clone()))?;
        if self.config.sets[index] != *expected {
            return Err(Error::Centeral(
                "This folder changed. Refresh and review it before changing sync mode.".into(),
            ));
        }
        self.require_no_staged_creation(&expected.id)?;
        let account = expected
            .account_id
            .as_deref()
            .ok_or(Error::UnconfirmedAccount)?;
        let client = self.checked_client(account).await?;
        if reviewed_provider
            .is_some_and(|reviewed| !client.shares_pinned_provider_generation(reviewed))
        {
            return Err(Error::Centeral(
                "The Provider changed. Review this folder's mode again before applying it.".into(),
            ));
        }
        let root = storage::directory(&expected.local_root, false)?;
        self.check_private_storage_overlap(&expected.local_root, &root)?;
        self.check_root_ownership(&expected.local_root, &root, Some(&expected.id))?;
        let state = self.state_dir()?;
        if recase::Journal::load(&state, &format!("recase-{}.json", expected.id))?.is_some() {
            return Err(Error::Centeral("Finish pending folder recovery before changing sync mode. All recovery data has been kept.".into()));
        }
        let baseline = self.load_manifest(&expected.id)?;
        applied::validate_mode_change(&state, &expected.id, &root, &baseline)?;
        self.config.sets[index].mode = mode;
        if mode != SyncMode::SendReceive {
            self.config.sets_version = 2;
        }
        self.persist_config()?;
        Ok(self.config.sets[index].clone())
    }

    /// Confirms only the exact unconfirmed attachment shown to the user.
    pub async fn confirm_account(
        &mut self,
        expected_set: &SyncSet,
        account_id: &str,
    ) -> Result<SyncSet> {
        self.confirm_account_inner(expected_set, account_id).await
    }

    fn check_private_storage_overlap(
        &self,
        local_root: &std::path::Path,
        local_dir: &Dir,
    ) -> Result<()> {
        // Check only admission to new data work. Existing recovery and removal
        // must remain available for an attachment saved by an older version.
        let ancestry = |path: &std::path::Path, pinned: &Dir| {
            storage::directory_ancestry(path, pinned).map_err(|error| {
                Error::Centeral(format!(
                    "cannot verify separation from CenteralSync's private configuration: {error}"
                ))
            })
        };
        let config_ancestors = ancestry(&self.config_path, &self.config_root)?;
        let local_ancestors = ancestry(local_root, local_dir)?;
        let config_identity = config_ancestors.last().expect("directory has an anchor");
        let local_identity = local_ancestors.last().expect("directory has an anchor");
        if config_ancestors.contains(local_identity) || local_ancestors.contains(config_identity) {
            return Err(Error::Centeral(
                "This folder overlaps CenteralSync's private configuration. Choose a separate folder that neither contains that configuration nor is inside it.".into(),
            ));
        }
        Ok(())
    }

    fn check_root_ownership(
        &self,
        local_root: &std::path::Path,
        local_dir: &Dir,
        current_set: Option<&str>,
    ) -> Result<()> {
        let local_metadata = local_dir.dir_metadata()?;
        for set in &self.config.sets {
            if current_set == Some(set.id.as_str()) {
                continue;
            }
            if set.local_root == local_root {
                return Err(Error::Centeral(
                    "this folder is already attached to another sync space; resolve the duplicate attachment before retrying".into(),
                ));
            }
            // Compare the safely opened directories, not their path spellings.
            // Missing roots cannot alias this accessible directory; other errors
            // leave ownership unknown and must not authorize another attachment.
            let existing_dir = match storage::directory(&set.local_root, false) {
                Ok(dir) => dir,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => {
                    return Err(Error::Centeral(format!(
                        "cannot verify existing sync folder {}: {error}",
                        set.local_root.display()
                    )));
                }
            };
            let existing_metadata = existing_dir.dir_metadata()?;
            if (local_metadata.dev(), local_metadata.ino())
                == (existing_metadata.dev(), existing_metadata.ino())
            {
                return Err(Error::Centeral(
                    "this folder is already attached to another sync space; resolve the duplicate attachment before retrying".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn remove_set(&mut self, id: &str) -> Result<()> {
        self.remove_set_inner(id, None)
    }

    /// Detaches only while the reviewed attachment configuration is unchanged.
    pub fn remove_set_expected(&mut self, expected: &SyncSet) -> Result<()> {
        self.remove_set_inner(&expected.id, Some(expected))
    }

    fn remove_set_inner(&mut self, id: &str, expected: Option<&SyncSet>) -> Result<()> {
        validate_id(id)?;
        let _lock = self.lock_for_mutation()?;
        self.require_expected_set(expected)?;
        self.require_no_staged_creation(id)?;
        if let Some(index) = self.config.sets.iter().position(|set| set.id == id) {
            self.recover_directory_recase(index, None)?;
            let state = self.state_dir()?;
            if applied::has_pending(&state, id)? {
                // Detach must not discard the only witness for an interrupted
                // replacement. Ordinary missing roots remain removable when
                // no pending filesystem mutation needs its original identity.
                let set = &self.config.sets[index];
                let root = storage::directory(&set.local_root, false)?;
                self.check_root_ownership(&set.local_root, &root, Some(id))?;
                let baseline = self.load_manifest(id)?;
                let mut progress = applied::Progress::open(&state, id, &root, &baseline)?;
                if let Err(error) = progress.recover(&root) {
                    return Err(self.record_preservation_error(index, error));
                }
            }
        }
        let marked = self.prepare_offline_detach(id)?;
        self.config.sets.retain(|set| set.id != id);
        self.persist_config()?;
        storage::remove(&self.state_dir()?, &format!("{id}.json"))?;
        if marked {
            self.recover_offline_detach()?;
        } else {
            self.clear_creation_metadata(id)?;
        }
        sync_bundle_journal::clear(&self.state_dir()?, id)?;
        applied::clear(&self.state_dir()?, id)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<()> {
        self.set_enabled_inner(id, enabled, None)
    }

    /// Changes automatic sync only while the reviewed attachment is unchanged.
    pub fn set_enabled_expected(&mut self, expected: &SyncSet, enabled: bool) -> Result<()> {
        self.set_enabled_inner(&expected.id, enabled, Some(expected))
    }

    fn set_enabled_inner(
        &mut self,
        id: &str,
        enabled: bool,
        expected: Option<&SyncSet>,
    ) -> Result<()> {
        validate_id(id)?;
        let _lock = self.lock_for_mutation()?;
        self.require_expected_set(expected)?;
        self.require_no_staged_creation(id)?;
        let index = self
            .config
            .sets
            .iter()
            .position(|set| set.id == id)
            .ok_or_else(|| Error::UnknownSet(id.into()))?;
        self.recover_directory_recase(index, None)?;
        self.config.sets[index].enabled = enabled;
        self.persist_config()
    }

    pub async fn groups() -> Result<Vec<GroupRecord>> {
        let client = connect().await?;
        client.groups().await.map_err(centeral_error)
    }

    pub async fn available_sets(&self) -> Result<Vec<AvailableSet>> {
        Ok(self.discover().await?.available)
    }

    pub async fn discover(&self) -> Result<SyncDiscovery> {
        if self.application.is_some() {
            return Err(application_scope::scoped_selection_required());
        }
        self.discover_inner().await
    }

    async fn discover_inner(&self) -> Result<SyncDiscovery> {
        let _lock = self
            .application
            .as_ref()
            .map(|_| storage::lock(&self.config_root))
            .transpose()?;
        self.check_application_store()?;
        let client = self.connect_client().await?;
        let account_id = client_account(&client).await?;
        register_for(&client, self.application_display_name()).await?;
        let attached = self
            .config
            .sets
            .iter()
            .filter(|set| set.account_id.as_deref() == Some(account_id.as_str()))
            .map(|set| set.id.as_str())
            .collect::<BTreeSet<_>>();
        let resources = client.list_resources().await.map_err(centeral_error)?;
        let mut names = BTreeMap::new();
        for resource in &resources {
            if resource.key.app_id != self.application_id() {
                continue;
            }
            let Some(id) = sync_access::bundle_member_id(&resource.key.resource_id) else {
                continue;
            };
            if attached.contains(id) {
                continue;
            }
            names.entry(id.to_owned()).or_insert_with(|| {
                resource
                    .metadata
                    .get("centeralsync.name")
                    .cloned()
                    .unwrap_or_else(|| "Shared folder".into())
            });
        }
        let mut available = Vec::new();
        for (id, name) in names {
            if let Some(can_write) =
                sync_access::discover_bundle_write_access(&client, &id, &resources).await?
            {
                available.push(AvailableSet {
                    id,
                    name,
                    account_id: account_id.clone(),
                    can_write: Some(can_write),
                });
            }
        }
        let groups = client.groups().await.map_err(centeral_error)?;
        let actual = client_account(&client).await?;
        if actual != account_id {
            return Err(Error::AccountMismatch {
                expected: account_id,
                actual,
            });
        }
        Ok(SyncDiscovery {
            account_id,
            groups,
            available,
        })
    }

    pub async fn sync(&mut self, id: &str) -> Result<SyncReport> {
        self.sync_inner(id, None).await
    }

    /// Synchronizes only the attachment configuration captured when work was admitted.
    pub async fn sync_expected(&mut self, expected: &SyncSet) -> Result<SyncReport> {
        self.sync_inner(&expected.id, Some(expected)).await
    }

    /// Optional synchronous observation on the original future. The callback
    /// must only update a bounded local slot/nonblocking wake; no IO or waiting.
    /// Success remains the returned report after all final bookkeeping, never
    /// a progress count or a completion event from this callback.
    pub async fn sync_expected_observed(
        &mut self,
        expected: &SyncSet,
        observer: &mut (dyn FnMut(SyncProgress) + Send),
    ) -> Result<SyncReport> {
        self.sync_inner_observed(
            &expected.id,
            Some(expected),
            None,
            Some(SyncObserver::Legacy(observer)),
        )
        .await
    }

    /// Adds sampled per-file payload observations without changing legacy observers.
    /// The callback runs synchronously on the original future, including clearing
    /// live file detail on error or cancellation. It must not perform IO or block.
    pub async fn sync_expected_observed_files(
        &mut self,
        expected: &SyncSet,
        observer: &mut (dyn FnMut(SyncObservation) + Send),
    ) -> Result<SyncReport> {
        self.sync_inner_observed(
            &expected.id,
            Some(expected),
            None,
            Some(SyncObserver::Files(observer)),
        )
        .await
    }

    /// Opt-in path-free completed-run evidence, returned only after the same
    /// durable finalization as the legacy report. This is not peer convergence.
    /// Disabled folders return no completion; errors return no successful result.
    pub async fn sync_expected_observed_completion(
        &mut self,
        expected: &SyncSet,
        observer: &mut (dyn FnMut(SyncObservation) + Send),
    ) -> Result<SyncRunResult> {
        self.sync_inner_observed_completion(
            &expected.id,
            Some(expected),
            None,
            Some(SyncObserver::Files(observer)),
            true,
        )
        .await
    }

    async fn sync_inner(&mut self, id: &str, expected: Option<&SyncSet>) -> Result<SyncReport> {
        self.sync_inner_with_managed(id, expected, None).await
    }

    async fn sync_inner_with_managed(
        &mut self,
        id: &str,
        expected: Option<&SyncSet>,
        managed: Option<std::sync::Arc<managed_existing::ManagedRun>>,
    ) -> Result<SyncReport> {
        self.sync_inner_observed(id, expected, managed, None).await
    }

    async fn sync_inner_observed(
        &mut self,
        id: &str,
        expected: Option<&SyncSet>,
        managed: Option<std::sync::Arc<managed_existing::ManagedRun>>,
        observer: Option<SyncObserver<'_>>,
    ) -> Result<SyncReport> {
        self.sync_inner_observed_completion(id, expected, managed, observer, false)
            .await
            .map(|result| result.report)
    }

    async fn sync_inner_observed_completion(
        &mut self,
        id: &str,
        expected: Option<&SyncSet>,
        managed: Option<std::sync::Arc<managed_existing::ManagedRun>>,
        observer: Option<SyncObserver<'_>>,
        capture_completion: bool,
    ) -> Result<SyncRunResult> {
        validate_id(id)?;
        let _lock = storage::lock(&self.config_root)?;
        let projected_copies = self.reload_config()?;
        self.recover_offline_detach()?;
        self.require_expected_set(expected)?;
        let index = self
            .config
            .sets
            .iter()
            .position(|set| set.id == id)
            .ok_or_else(|| Error::UnknownSet(id.into()))?;
        if !self.config.sets[index].enabled {
            // Keep disabled-set recovery/removal behavior without Provider traffic.
            self.recover_directory_recase(index, None)?;
            return Ok(SyncRunResult {
                report: SyncReport::default(),
                completed: None,
            });
        }
        let mut run_observation = RunObservation::new(observer);
        let set = &self.config.sets[index];
        let root = match &managed {
            Some(run) => run.root_directory()?,
            None => storage::directory(&set.local_root, false)?,
        };
        self.check_private_storage_overlap(&set.local_root, &root)?;
        // Legacy configurations remain loadable/removable, but another saved
        // space must not share this root, even while that other space is disabled.
        // Keep the checked directory pinned through recovery and synchronization.
        self.check_root_ownership(&set.local_root, &root, Some(&set.id))?;
        let account_id = self.config.sets[index]
            .account_id
            .as_deref()
            .ok_or(Error::UnconfirmedAccount)?;
        let client = if let Some(run) = managed {
            managed_existing::client_for(run, &self.config.sets[index]).await?
        } else {
            let client = self.checked_client(account_id).await?;
            if let Some(native) = &self.native_session {
                run_observation.action_publisher = native.action_publisher.clone();
                managed_data::EngineDataClient::Native {
                    client,
                    session: native.session.clone(),
                    attachment: native.attachment.clone(),
                }
            } else {
                managed_data::EngineDataClient::Ordinary(client)
            }
        };
        client.check_local().await.map_err(centeral_error)?;
        if projected_copies {
            // Authentication precedes mutations, including recovery retirement.
            self.persist_config()?;
        }
        self.recover_directory_recase(index, Some(&root))?;
        let set = self.config.sets[index].clone();
        let saved_base = self.load_manifest(&set.id)?;
        let mut progress =
            applied::Progress::open(&self.state_dir()?, &set.id, &root, &saved_base)?;
        if let Err(error) = progress.recover(&root) {
            return Err(self.record_preservation_error(index, error));
        }
        let preserved_before = self.config.sets[index].preserved_copies.len();
        let recovered = progress.preserved();
        if !recovered.is_empty() {
            let mut known_preserved = self.config.sets[index]
                .preserved_copies
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            for location in recovered {
                if known_preserved.insert(location.clone()) {
                    self.config.sets[index].preserved_copies.push(location);
                }
            }
        }
        if self.config.sets[index].preserved_copies.len() != preserved_before {
            self.persist_config()?;
        }
        if let Some(client) = client.ordinary_metadata() {
            register_for(client, self.application_display_name()).await?;
        }
        let files_id = files_resource(&set.id);
        let manifest_id = manifest_resource(&set.id);
        let entries_id = entries_resource(&set.id);
        let bundle = match &client {
            managed_data::EngineDataClient::Ordinary(client)
            | managed_data::EngineDataClient::Native { client, .. } => {
                ensure_sync_bundle(client, &set, &self.state_dir()?).await?
            }
            managed_data::EngineDataClient::Managed { run } => {
                run.check().await?;
                run.binding.approval.intent.expected_bundle.clone()
            }
        };
        client.check_local().await.map_err(centeral_error)?;
        if self.config.sets[index].resource_creation_pending {
            self.config.sets[index].resource_creation_pending = false;
            self.persist_config()?;
        }

        let base = progress.overlay(&saved_base);
        run_observation.phase(SyncPhase::Scanning);
        let mut raw_local = scan_directory(&root, &self.config.device_id)?;
        reconcile_baseline_spellings(&root, &mut raw_local, &base)?;
        run_observation.phase(SyncPhase::Comparing);
        let retained_raw = progress.raw_observations(&raw_local, &base);
        let mut local = raw_local;
        preserve_unchanged_metadata(&mut local, &base)?;
        let first_observations = first_observation_paths(&base, &local, &progress);
        progress.observe(
            &mut local,
            &retained_raw,
            &base,
            &self.config.device_id,
            unix_millis(),
        )?;
        drop(retained_raw);
        run_observation.phase(SyncPhase::CheckingChanges);
        let remote =
            read_remote_manifest(&client, &manifest_id, &entries_id, &self.config_root).await?;
        run_observation.phase(SyncPhase::Comparing);
        let metadata_checks = adopt_first_remote_metadata(&mut local, &remote, &first_observations);
        let (mut merged, mut actions, conflicts) = plan_manifests(
            set.mode,
            &base,
            &local,
            &remote,
            &self.config.device_id,
            unix_millis(),
        )?;
        // The plan owns its winners. Keep the durable baseline and journal for
        // recovery, but release temporary comparison data before applying it.
        drop(base);
        drop(first_observations);
        actions.extend(metadata_checks);
        actions.sort_by_key(|action| {
            !matches!(action, Action::DeleteLocal(_) | Action::DeleteRemote(_))
        });
        if set.mode.publishes() {
            apply_upload_layouts(&mut merged, &remote)?;
        }
        validate_manifest(&merged)?;
        validate_live_path_lengths(&merged)?;
        if set.mode.publishes()
            && let Some(client) = client.ordinary_metadata()
        {
            require_configured_group_shares(client, &set, &bundle).await?;
        }
        client.check_local().await.map_err(centeral_error)?;
        // Resolve all planned old-spelling deletions before moving directories.
        run_observation.planned(&actions);
        // A later interruption cannot turn a moved, still-live old child into a
        // new local creation at an intermediate spelling.
        let deletions = actions
            .iter()
            .filter_map(|action| match action {
                Action::DeleteLocal(path) => Some(path.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut report = SyncReport {
            conflicts,
            ..SyncReport::default()
        };
        let mut listings_changed = false;
        let mut verification = FileVerification::default();
        for path in deletions {
            run_observation.phase(SyncPhase::Applying);
            let expected = &merged.entries[&path];
            progress.begin_delete_local(&root, &path, saved_base.entries.get(&path), expected)?;
            let result = verification.preserve_current_by(
                &root,
                &path,
                local.entries.get(&path),
                |parent, name, prefix| {
                    let outcome = storage::claim_delete_with(parent, name, prefix, |claim| {
                        progress.backup(claim)
                    })?;
                    progress.resolve_delete_claim(&path, outcome)
                },
            );
            let claim = match result {
                Ok(value) => value,
                Err(error) => return Err(self.record_preservation_error(index, error)),
            };
            if let Err(error) = progress.commit() {
                let error = match &claim {
                    Some(claim) => Error::Preserved {
                        message: error.to_string(),
                        location: claim.location.clone(),
                    },
                    None => error,
                };
                return Err(self.record_preservation_error(index, error));
            }
            if let Some(claim) = claim {
                self.config.sets[index]
                    .preserved_copies
                    .push(claim.location.clone());
                report.preserved_local.push(claim.location);
                listings_changed = true;
            }
            local.entries.remove(&path);
            report.deleted_local += 1;
            run_observation.handled();
        }
        actions.retain(|action| !matches!(action, Action::DeleteLocal(_)));
        if listings_changed {
            // Pending recase makes raw journal paths ambiguous for a read-only
            // listing. Publish the deletion batch before entering that phase.
            self.persist_config()?;
            listings_changed = false;
        }
        if set.mode.receives() {
            run_observation.phase(SyncPhase::Applying);
            self.apply_directory_recases(
                index,
                &root,
                &merged,
                &mut local,
                &mut progress,
                &mut report.preserved_local,
            )?;
        }
        let records = if set.mode.publishes() {
            outgoing_records(&merged, &remote)?
        } else {
            Vec::new()
        };
        // The owned record batch and merged winners no longer borrow this snapshot.
        // Release it before payload operations can suspend the run.
        drop(remote);
        let mut metadata_checks = Vec::new();
        for action in actions {
            client.check_local().await.map_err(centeral_error)?;
            match action {
                Action::Upload(path) => {
                    run_observation.phase(SyncPhase::Uploading);
                    let expected = &merged.entries[&path];
                    let mut snapshot = verification.verified_snapshot(
                        &root,
                        &path,
                        expected,
                        &self.config_root,
                    )?;
                    upload_file(
                        &client,
                        &files_id,
                        &path,
                        &mut snapshot,
                        expected,
                        &mut run_observation,
                    )
                    .await?;
                    report.uploaded += 1;
                    run_observation.handled();
                }
                Action::Download(path, expected_hash) => {
                    run_observation.phase(SyncPhase::Downloading);
                    let expected = &merged.entries[&path];
                    debug_assert_eq!(expected.content_hash, expected_hash);
                    let result = download_file_recorded(
                        &client,
                        &files_id,
                        &path,
                        expected,
                        &root,
                        DownloadProgress {
                            local: local.entries.get(&path),
                            baseline: saved_base.entries.get(&path),
                            journal: &mut progress,
                            verification: &mut verification,
                        },
                        &mut run_observation,
                    )
                    .await;
                    let preserved = match result {
                        Ok(value) => value,
                        Err(error) => return Err(self.record_preservation_error(index, error)),
                    };
                    if let Some(location) = preserved {
                        self.config.sets[index]
                            .preserved_copies
                            .push(location.clone());
                        report.preserved_local.push(location);
                        listings_changed = true;
                    }
                    report.downloaded += 1;
                    run_observation.handled();
                }
                Action::VerifyLocal(path) => metadata_checks.push(path),
                Action::DeleteRemote(path) => {
                    // Keep payloads until reference-aware garbage collection is
                    // available: old manifests and concurrent peers may need them.
                    let _ = path;
                    report.deleted_remote += 1;
                }
                Action::DeleteLocal(_) => unreachable!("local deletions precede recasing"),
            }
        }
        run_observation.phase(SyncPhase::Finalizing);
        for record in records {
            client
                .log_append(&entries_id, record)
                .await
                .map_err(centeral_error)?;
        }
        client.check_local().await.map_err(centeral_error)?;
        for path in metadata_checks {
            verification.verify_current(&root, &path, Some(&merged.entries[&path]))?;
        }
        drop(verification);
        if listings_changed {
            // A matching Finish may retire the retry log on the next operation.
            // Its committed backup listing must already be independently durable.
            self.persist_config()?;
        }
        progress.finish(&merged)?;
        self.save_manifest(&set.id, &merged)?;
        self.config.sets[index].last_sync_ms = Some(unix_millis());
        self.persist_config()?;
        progress.clear()?;
        // No extra filesystem read or second manifest allocation. An unavailable
        // observation must not turn committed data work into an apparent failure.
        let completed = if capture_completion {
            completed_run::completion(self.application_id(), &set, &bundle, &merged, &report)
        } else {
            None
        };
        Ok(SyncRunResult { report, completed })
    }

    fn recover_directory_recase(&mut self, index: usize, pinned_root: Option<&Dir>) -> Result<()> {
        let state = self.state_dir()?;
        let name = format!("recase-{}.json", self.config.sets[index].id);
        if let Some(journal) = recase::Journal::load(&state, &name)? {
            let opened_root;
            let root = match pinned_root {
                Some(root) => root,
                None => {
                    opened_root = storage::directory(&self.config.sets[index].local_root, false)?;
                    &opened_root
                }
            };
            // Removal, enabling and disabled sync may also encounter a real
            // recovery journal. Keep it intact until shared-root ownership is
            // resolved, then complete recovery through this same checked handle.
            self.check_root_ownership(
                &self.config.sets[index].local_root,
                root,
                Some(&self.config.sets[index].id),
            )?;
            if let Err(error) = journal.complete(root) {
                return Err(self.record_preservation_error(index, error));
            }
            journal.rewrite_preserved(&mut self.config.sets[index].preserved_copies);
            self.persist_config()?;
            let saved = self.load_manifest(&self.config.sets[index].id)?;
            let mut progress =
                applied::Progress::open(&state, &self.config.sets[index].id, root, &saved)?;
            progress.rewrite_preserved(&journal)?;
            recase::clear(&state, &name)?;
        }
        Ok(())
    }

    fn apply_directory_recases(
        &mut self,
        index: usize,
        root: &Dir,
        merged: &Manifest,
        local: &mut Manifest,
        progress: &mut applied::Progress,
        preserved: &mut Vec<String>,
    ) -> Result<()> {
        let state = self.state_dir()?;
        let name = format!("recase-{}.json", self.config.sets[index].id);
        let wanted = recase::ordered_parents(merged)?;
        let mut remaining = wanted.len();
        while let Some((old, new)) = recase::next(root, &wanted)? {
            if remaining == 0 {
                return Err(Error::Centeral(
                    "directory spellings kept changing; retry synchronization".into(),
                ));
            }
            remaining -= 1;
            let journal = recase::Journal::begin(root, &state, &name, old, new)?;
            if let Err(error) = journal.complete(root) {
                return Err(self.record_preservation_error(index, error));
            }
            journal.rewrite_preserved(&mut self.config.sets[index].preserved_copies);
            self.persist_config()?;
            // Rebase every retained physical backup location before clear.
            progress.rewrite_preserved(&journal)?;
            journal.rewrite_preserved(preserved);
            recase::clear(&state, &name)?;
            recase::rebase_local(local, &journal.old, &journal.new)?;
        }
        Ok(())
    }

    fn state_dir(&self) -> Result<Dir> {
        match self.config_root.symlink_metadata("state") {
            Ok(metadata) if !metadata.is_dir() => return Err(Error::UnsafePath("state".into())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.config_root.create_dir("state")?;
            }
            Err(error) => return Err(error.into()),
        }
        use cap_fs_ext::DirExt;
        Ok(self.config_root.open_dir_nofollow("state")?)
    }

    fn load_manifest(&self, id: &str) -> Result<Manifest> {
        validate_id(id)?;
        let manifest = match storage::read_optional(&self.state_dir()?, &format!("{id}.json"))? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Manifest::default(),
        };
        validate_manifest(&manifest)?;
        Ok(manifest)
    }

    fn save_manifest(&self, id: &str, manifest: &Manifest) -> Result<()> {
        validate_id(id)?;
        validate_manifest(manifest)?;
        storage::atomic_write_with(&self.state_dir()?, &format!("{id}.json"), |writer| {
            Self::write_manifest(writer, manifest)
        })
    }

    fn write_manifest(writer: &mut dyn Write, manifest: &Manifest) -> Result<()> {
        // Batch serde's small writes before crossing the atomic writer's
        // trait-object boundary, without retaining the encoded document.
        let mut buffered = std::io::BufWriter::with_capacity(32 * 1024, writer);
        let result = serde_json::to_writer_pretty(&mut buffered, manifest)
            .map_err(Self::manifest_write_error)
            .and_then(|()| buffered.flush().map_err(Error::from));
        // A failed write must never be retried by BufWriter's destructor.
        drop(buffered.into_parts());
        result
    }

    fn manifest_write_error(error: serde_json::Error) -> Error {
        if error.is_io() {
            Error::Io(error.into())
        } else {
            Error::State(error)
        }
    }

    // Call only after reloading under operation.lock. A stale UI or second
    // process must not retarget an admitted action by replacing its attachment.
    // Sync progress and preservation records may advance in another client;
    // those do not change which attachment the user reviewed. Keep the freshly
    // reloaded metadata instead of requiring or restoring the caller's copy.
    fn require_expected_set(&self, expected: Option<&SyncSet>) -> Result<()> {
        if let Some(expected) = expected
            && !self
                .config
                .sets
                .iter()
                .any(|current| current.same_attachment_configuration(expected))
        {
            return Err(Error::Centeral(
                "This folder attachment changed. Refresh and review it before trying again.".into(),
            ));
        }
        Ok(())
    }

    fn persist_config(&self) -> Result<()> {
        managed_existing::check_store(&self.config_root, self.managed_binding.as_ref())?;
        application_scope::check_marker(&self.config_root, self.application.as_ref())?;
        application_scope::check_config(&self.config, self.application.as_ref())?;
        storage::atomic_write(
            &self.config_root,
            self.config_filename(),
            &self.encode_store_config()?,
        )
    }

    fn lock_for_mutation(&mut self) -> Result<std::fs::File> {
        let lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        self.recover_offline_detach()?;
        Ok(lock)
    }

    fn reload_config(&mut self) -> Result<bool> {
        managed_existing::check_store(&self.config_root, self.managed_binding.as_ref())?;
        application_scope::check_marker(&self.config_root, self.application.as_ref())?;
        // Startup does not own the operation lock. Avoid combining an old config
        // with a journal that another process has just materialized and retired.
        for _ in 0..3 {
            let bytes = storage::read_optional(&self.config_root, self.config_filename())?
                .ok_or_else(|| {
                    Error::Centeral("synchronization configuration disappeared".into())
                })?;
            let mut config = self.decode_store_config(&bytes)?;
            validate_config(&config)?;
            application_scope::check_config(&config, self.application.as_ref())?;
            let projected = Self::project_preserved(&self.config_root, &mut config)?;
            if storage::read_optional(&self.config_root, self.config_filename())?.as_ref()
                == Some(&bytes)
            {
                self.config = config;
                return Ok(projected);
            }
        }
        Err(Error::Centeral(
            "synchronization configuration changed while loading retained copies; retry loading"
                .into(),
        ))
    }

    fn project_preserved(config_root: &Dir, config: &mut Config) -> Result<bool> {
        use cap_fs_ext::DirExt;
        let state = match config_root.open_dir_nofollow("state") {
            Ok(state) => state,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let mut changed = false;
        for set in &mut config.sets {
            let recovered = (|| -> Result<Vec<String>> {
                // Every copy is materialized before recase begins. Until recovery
                // completes, merging its old journal paths would invent stale names.
                if recase::Journal::load(&state, &format!("recase-{}.json", set.id))?.is_some() {
                    return Ok(Vec::new());
                }
                applied::preserved_for_listing(&state, &set.id)
            })().map_err(|error| Error::Centeral(format!(
                "cannot read retained copies for sync space {}: {error}; recovery data has been kept",
                set.id,
            )))?;
            if recovered.is_empty() {
                continue;
            }
            let mut known = set
                .preserved_copies
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            for location in recovered {
                if known.insert(location.clone()) {
                    set.preserved_copies.push(location);
                    changed = true;
                }
            }
        }
        Ok(changed)
    }

    fn record_preservation_error(&mut self, index: usize, error: Error) -> Error {
        if let Error::Preserved { message, location } = error {
            if !self.config.sets[index].preserved_copies.contains(&location) {
                self.config.sets[index]
                    .preserved_copies
                    .push(location.clone());
            }
            let message = match self.persist_config() {
                Ok(()) => message,
                Err(failure) => format!("{message}; cannot persist recovery listing: {failure}"),
            };
            Error::Preserved { message, location }
        } else {
            error
        }
    }

    async fn connect_client(&self) -> Result<Client> {
        if self.managed_binding.is_some() {
            return Err(Error::Centeral(
                "Managed folders require their retained scoped data transport.".into(),
            ));
        }
        self.check_application_store()?;
        if let Some(native) = &self.native_session {
            return native
                .session
                .lock()
                .await
                .metadata_client()
                .await
                .map_err(centeral_error);
        }
        let client = match (&self.provider_endpoint, &self.endpoint_path) {
            (Some(endpoint), _) => {
                Client::connect_to_endpoint(self.application_id(), endpoint.clone())
                    .await
                    .map_err(|_| Error::CenteralUnavailable)?
            }
            (None, Some(path)) => Client::connect_to(self.application_id(), path)
                .await
                .map_err(|_| Error::CenteralUnavailable)?,
            (None, None) => Client::connect(self.application_id())
                .await
                .map_err(|_| Error::CenteralUnavailable)?,
        };
        client
            .pin_provider_generation()
            .await
            .map_err(centeral_error)
    }

    async fn checked_client(&self, expected: &str) -> Result<Client> {
        validate_account(expected)?;
        let client = self.connect_client().await?;
        let actual = client_account(&client).await?;
        if actual != expected {
            return Err(Error::AccountMismatch {
                expected: expected.into(),
                actual,
            });
        }
        Ok(client)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Upload(String),
    Download(String, String),
    VerifyLocal(String),
    DeleteRemote(String),
    DeleteLocal(String),
}

// Yield every input key exactly once in String order, borrowing all entries.
fn manifest_rows<'a>(
    base: &'a Manifest,
    local: &'a Manifest,
    remote: &'a Manifest,
) -> impl Iterator<Item = (&'a String, [Option<&'a ManifestEntry>; 3])> {
    let mut base_entries = base.entries.iter().peekable();
    let mut local_entries = local.entries.iter().peekable();
    let mut remote_entries = remote.entries.iter().peekable();
    std::iter::from_fn(move || {
        let path = [
            base_entries.peek().map(|(path, _)| *path),
            local_entries.peek().map(|(path, _)| *path),
            remote_entries.peek().map(|(path, _)| *path),
        ]
        .into_iter()
        .flatten()
        .min()?;
        let entries = [
            base_entries
                .next_if(|(key, _)| *key == path)
                .map(|(_, entry)| entry),
            local_entries
                .next_if(|(key, _)| *key == path)
                .map(|(_, entry)| entry),
            remote_entries
                .next_if(|(key, _)| *key == path)
                .map(|(_, entry)| entry),
        ];
        Some((path, entries))
    })
}

// Keep the established total order without cloning candidates to compare them.
fn newest_ref<'a>(
    left: Option<&'a ManifestEntry>,
    right: Option<&'a ManifestEntry>,
) -> Option<&'a ManifestEntry> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let key = |entry: &'a ManifestEntry| {
                (
                    entry.modified_ms,
                    &entry.origin,
                    &entry.content_hash,
                    entry.deleted,
                    entry.size,
                    entry.chunks,
                    &entry.object_key,
                )
            };
            Some(if key(left) >= key(right) { left } else { right })
        }
        (left, right) => left.or(right),
    }
}

fn merge_manifests(
    base: &Manifest,
    local_scan: &Manifest,
    remote: &Manifest,
    local_origin: &str,
    now: u64,
) -> (Manifest, Vec<Action>, usize) {
    let mut merged = Manifest::default();
    let mut actions = Vec::new();
    let mut conflicts = 0;
    for (path, [baseline, scanned, remote_entry]) in manifest_rows(base, local_scan, remote) {
        let deletion = baseline
            .filter(|entry| scanned.is_none() && !entry.deleted)
            .map(|entry| ManifestEntry {
                content_hash: String::new(),
                size: 0,
                modified_ms: now.max(entry.modified_ms.saturating_add(1)),
                deleted: true,
                origin: local_origin.into(),
                chunks: 0,
                object_key: None,
            });
        let local = scanned
            .or(deletion.as_ref())
            .or(baseline.filter(|entry| entry.deleted));
        let local_changed = local != baseline;
        // A restored or incomplete Provider history must not undo an accepted revision.
        // Keep the actual remote entry below so the winning revision is republished.
        let remote_changed =
            remote_entry.is_some() && newest_ref(remote_entry, baseline) != baseline;
        let winner = match (local_changed, remote_changed) {
            (true, true) => {
                if local != remote_entry {
                    conflicts += 1;
                }
                newest_ref(local, remote_entry)
            }
            (true, false) => local,
            (false, true) => remote_entry,
            (false, false) => local.or(remote_entry),
        };
        let Some(winner) = winner else { continue };
        if Some(winner) != remote_entry {
            if winner.deleted {
                actions.push(Action::DeleteRemote(path.clone()));
            } else {
                actions.push(Action::Upload(path.clone()));
            }
        }
        if Some(winner) != local {
            if winner.deleted {
                // A tombstone for an absent spelling must not resolve and
                // remove its live case alias on an insensitive filesystem.
                if local.is_some_and(|entry| !entry.deleted) {
                    actions.push(Action::DeleteLocal(path.clone()));
                }
            } else if local.is_some_and(|entry| {
                !entry.deleted
                    && entry.content_hash == winner.content_hash
                    && entry.size == winner.size
            }) {
                // Metadata and chunk-layout changes do not need a replacement,
                // but recheck the bytes after network waits before saving state.
                actions.push(Action::VerifyLocal(path.clone()));
            } else {
                actions.push(Action::Download(path.clone(), winner.content_hash.clone()));
            }
        }
        merged.entries.insert(path.clone(), winner.clone());
    }
    (merged, actions, conflicts)
}

fn next_revision(previous: u64) -> Result<u64> {
    previous
        .checked_add(1)
        .filter(|time| *time <= i64::MAX as u64)
        .ok_or_else(|| Error::Centeral("sync revision cannot advance".into()))
}

fn reconcile_baseline_spellings(
    root: &Dir,
    scanned: &mut Manifest,
    baseline: &Manifest,
) -> Result<()> {
    reconcile_baseline_spellings_with(
        scanned,
        baseline,
        |actual, requested| {
            let actual = storage::read(root, actual)?;
            let requested = match storage::read(root, requested) {
                Ok(file) => file,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            let actual = actual.metadata()?;
            let requested = requested.metadata()?;
            if (actual.dev(), actual.ino()) != (requested.dev(), requested.ino()) {
                return Err(Error::Centeral(
                    "local file identity changed while reconciling its spelling; retry synchronization"
                        .into(),
                ));
            }
            Ok(true)
        },
        |actual, requested| {
            let identity = |path: &str| -> Result<(u64, u64)> {
                let (parent, name) = storage::parent(root, path, false)?;
                let directory = parent.open_dir_nofollow(&name)?;
                let metadata = directory.dir_metadata()?;
                Ok((metadata.dev(), metadata.ino()))
            };
            let actual = identity(actual)?;
            let requested = match identity(requested) {
                Ok(identity) => identity,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            // Distinct existing directories are not a spelling alias. Empty
            // old directories need not appear in the scanned file manifest.
            Ok(actual == requested)
        },
    )
}

fn reconcile_baseline_spellings_with(
    scanned: &mut Manifest,
    baseline: &Manifest,
    mut same_file: impl FnMut(&str, &str) -> Result<bool>,
    mut same_directory: impl FnMut(&str, &str) -> Result<bool>,
) -> Result<()> {
    fn index_spelling<'a>(index: &mut BTreeMap<String, Option<&'a str>>, path: &'a str) {
        index
            .entry(path.nfc().collect::<String>())
            .and_modify(|candidate| {
                if candidate.is_some_and(|existing| existing != path) {
                    *candidate = None;
                }
            })
            .or_insert(Some(path));
    }
    fn joined(parent: &str, name: &str) -> String {
        if parent.is_empty() {
            name.to_owned()
        } else {
            format!("{parent}/{name}")
        }
    }

    // The actual scan must be unambiguous. A recovery overlay may temporarily
    // contain old and newly committed live aliases before observe restores a
    // recorded deletion, so it is not validated as a final merged manifest.
    validate_manifest(scanned)?;
    let mut live = BTreeMap::new();
    let mut directories = BTreeMap::new();
    for (path, entry) in &baseline.entries {
        if !entry.deleted {
            index_spelling(&mut live, path);
            let mut prefix = path.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                index_spelling(&mut directories, parent);
                prefix = parent;
            }
        }
    }
    // Each raw directory gets one chosen spelling, reused by every descendant.
    // The flag blocks deeper overrides after an ambiguous or missing alias.
    let mut parents: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut projected: Option<BTreeMap<String, ManifestEntry>> = None;
    for (path, entry) in &scanned.entries {
        let (raw_parent, raw_name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut chosen_parent = String::new();
        let mut blocked = false;
        if !raw_parent.is_empty()
            && let Some((chosen, inherited)) = parents.get(raw_parent)
        {
            // A complete cached parent already resolved every ancestor. Reuse
            // its final state; the full walk would make no directory probes.
            chosen_parent = chosen.clone();
            blocked = *inherited;
        } else {
            let mut prefix = String::new();
            for component in raw_parent.split('/').filter(|part| !part.is_empty()) {
                prefix = joined(&prefix, component);
                // The full raw parent was absent above; preceding insertions
                // are strictly shorter raw prefixes, so it is still absent.
                if prefix.len() < raw_parent.len()
                    && let Some((chosen, inherited)) = parents.get(&prefix)
                {
                    chosen_parent = chosen.clone();
                    blocked = *inherited;
                    continue;
                }
                let fallback = joined(&chosen_parent, component);
                let candidate = directories.get(&prefix.nfc().collect::<String>());
                blocked |= matches!(candidate, Some(None));
                let mut requested = fallback.clone();
                if !blocked && let Some(Some(candidate)) = candidate {
                    requested = joined(
                        &chosen_parent,
                        candidate
                            .rsplit_once('/')
                            .map_or(*candidate, |(_, name)| name),
                    );
                }
                if requested != prefix && !same_directory(&prefix, &requested)? {
                    // A missing requested name is a real rename on a filesystem
                    // where normalization spellings are distinct. Preserve it.
                    blocked = true;
                    if requested == fallback {
                        return Err(Error::Centeral(
                            "local directory changed while reconciling its parent; retry synchronization"
                                .into(),
                        ));
                    }
                    requested = fallback;
                    if requested != prefix && !same_directory(&prefix, &requested)? {
                        return Err(Error::Centeral(
                            "local directory changed while reconciling its parent; retry synchronization"
                                .into(),
                        ));
                    }
                }
                parents.insert(prefix.clone(), (requested.clone(), blocked));
                chosen_parent = requested;
            }
        }

        let mut chosen_name = raw_name;
        if !blocked
            && !baseline
                .entries
                .get(path)
                .is_some_and(|entry| !entry.deleted)
            && let Some(Some(candidate)) = live.get(&path.nfc().collect::<String>())
        {
            chosen_name = candidate
                .rsplit_once('/')
                .map_or(*candidate, |(_, name)| name);
        }
        let mut requested = joined(&chosen_parent, chosen_name);
        if chosen_name != raw_name && !same_file(path, &requested)? {
            requested = joined(&chosen_parent, raw_name);
        }
        if projected.is_none() && requested != *path {
            // Earlier paths kept their spelling. Materialize only that prefix
            // once a change actually requires an owned replacement manifest.
            let mut prefix = BTreeMap::new();
            for (path, entry) in scanned.entries.range(..path.clone()) {
                prefix.insert(path.clone(), entry.clone());
            }
            projected = Some(prefix);
        }
        if let Some(projected) = &mut projected
            && projected.insert(requested.clone(), entry.clone()).is_some()
        {
            return Err(Error::UnsafePath(format!(
                "ambiguous normalized baseline spelling: {requested}"
            )));
        }
    }
    if let Some(entries) = projected {
        let projected = Manifest { entries };
        validate_manifest(&projected)?;
        // Commit only after the entire parent plan and all identities agree.
        // Content metadata, baseline tombstones and journal state remain intact.
        *scanned = projected;
    }
    // With no spelling changes, scanned is still the validated original.
    Ok(())
}

fn first_observation_paths(
    baseline: &Manifest,
    local: &Manifest,
    progress: &applied::Progress,
) -> BTreeSet<String> {
    local
        .entries
        .keys()
        .filter(|path| !baseline.entries.contains_key(*path) && !progress.has_observation(path))
        .cloned()
        .collect()
}

fn adopt_first_remote_metadata(
    local: &mut Manifest,
    remote: &Manifest,
    first_observations: &BTreeSet<String>,
) -> Vec<Action> {
    let mut checks = Vec::new();
    for path in first_observations {
        let Some(current) = local.entries.get_mut(path) else {
            continue;
        };
        let Some(known) = remote.entries.get(path) else {
            continue;
        };
        if !current.deleted
            && !known.deleted
            && current.content_hash == known.content_hash
            && current.size == known.size
        {
            // Only this attempt's first observation can adopt an equal remote
            // revision. Keep durable retry intent intact until normal finish.
            *current = known.clone();
            checks.push(Action::VerifyLocal(path.clone()));
        }
    }
    checks
}

fn preserve_unchanged_metadata(local: &mut Manifest, baseline: &Manifest) -> Result<()> {
    if local.entries.is_empty() || baseline.entries.is_empty() {
        return Ok(());
    }
    // Walk similarly sized ordered maps once. A small scan against a much
    // larger saved manifest keeps point lookups instead of walking its tail.
    if local.entries.len() >= 64 && local.entries.len() >= baseline.entries.len() {
        let mut saved = baseline.entries.iter().peekable();
        preserve_matching_metadata(local.entries.iter_mut().filter_map(|(path, entry)| {
            while saved.peek().is_some_and(|(key, _)| *key < path) {
                saved.next();
            }
            if saved.peek().is_some_and(|(key, _)| *key == path) {
                saved.next().map(|(_, previous)| (path, entry, previous))
            } else {
                None
            }
        }))
    } else {
        preserve_matching_metadata(local.entries.iter_mut().filter_map(|(path, entry)| {
            baseline
                .entries
                .get(path)
                .map(|previous| (path, entry, previous))
        }))
    }
}

fn preserve_matching_metadata<'a>(
    entries: impl Iterator<Item = (&'a String, &'a mut ManifestEntry, &'a ManifestEntry)>,
) -> Result<()> {
    for (path, entry, previous) in entries {
        if !previous.deleted
            && previous.content_hash == entry.content_hash
            && previous.size == entry.size
        {
            // The scan already owns equal content. Reuse exact-sized
            // strings without retaining larger buffers for saved fields.
            // Name every field so new metadata requires an explicit choice.
            let ManifestEntry {
                content_hash,
                size: _,
                modified_ms,
                deleted,
                origin,
                chunks,
                object_key,
            } = previous;
            if entry.content_hash.capacity() != content_hash.len() {
                entry.content_hash = content_hash.clone();
            }
            entry.modified_ms = *modified_ms;
            entry.deleted = *deleted;
            copy_metadata_string(&mut entry.origin, origin);
            entry.chunks = *chunks;
            match (&mut entry.object_key, object_key) {
                (Some(current), Some(saved)) => copy_metadata_string(current, saved),
                (current, saved) => *current = saved.clone(),
            }
        } else {
            let next = previous
                .modified_ms
                .checked_add(1)
                .filter(|time| *time <= i64::MAX as u64)
                .ok_or_else(|| Error::Centeral(format!("timestamp cannot advance for {path}")))?;
            entry.modified_ms = entry.modified_ms.max(next);
        }
    }
    Ok(())
}

fn copy_metadata_string(current: &mut String, saved: &str) {
    if current.capacity() == saved.len() {
        current.clear();
        current.push_str(saved);
    } else {
        *current = saved.to_owned();
    }
}

#[cfg(test)]
fn newest(left: Option<ManifestEntry>, right: Option<ManifestEntry>) -> Option<ManifestEntry> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let left_key = (
                left.modified_ms,
                &left.origin,
                &left.content_hash,
                left.deleted,
                left.size,
                left.chunks,
                &left.object_key,
            );
            let right_key = (
                right.modified_ms,
                &right.origin,
                &right.content_hash,
                right.deleted,
                right.size,
                right.chunks,
                &right.object_key,
            );
            Some(if left_key >= right_key { left } else { right })
        }
        (left, right) => left.or(right),
    }
}

async fn connect() -> Result<Client> {
    Client::connect(APP_ID)
        .await
        .map_err(|_| Error::CenteralUnavailable)?
        .pin_provider_generation()
        .await
        .map_err(centeral_error)
}

async fn client_account(client: &Client) -> Result<String> {
    let (account, _) = client.identity().await.map_err(centeral_error)?;
    validate_account(&account)?;
    Ok(account)
}

fn validate_account(account: &str) -> Result<()> {
    if !is_hex(account, 64) {
        return Err(Error::Centeral("invalid Centeral account identity".into()));
    }
    Ok(())
}

#[cfg(test)]
async fn register(client: &Client) -> Result<()> {
    register_for(client, APP_DISPLAY_NAME).await
}

async fn register_for(client: &Client, display_name: &str) -> Result<()> {
    client
        .register_app(display_name, Vec::new())
        .await
        .map(|_| ())
        .map_err(centeral_error)
}

async fn read_remote_manifest(
    client: &(impl managed_data::SyncDataClient + ?Sized),
    manifest_id: &str,
    entries_id: &str,
    temporary_dir: &Dir,
) -> Result<Manifest> {
    let manifest = read_legacy_manifest(client, manifest_id, temporary_dir).await?;
    let started = std::time::Instant::now();
    read_remote_log_with(
        manifest,
        |start, limit| async move {
            client
                .log_read(entries_id, start, limit)
                .await
                .map_err(centeral_error)
        },
        || started.elapsed(),
    )
    .await
}

async fn read_remote_log_with<Read, Response, Elapsed>(
    mut manifest: Manifest,
    mut read: Read,
    elapsed: Elapsed,
) -> Result<Manifest>
where
    Read: FnMut(u64, u32) -> Response,
    Response: std::future::Future<Output = Result<Vec<Vec<u8>>>>,
    Elapsed: Fn() -> std::time::Duration,
{
    // Bound live-tail chasing without accepting a partial view. An entered request
    // retains its existing timeout/cancellation behavior; check its reply as well.
    let check_budget = || {
        if elapsed() >= REMOTE_LOG_READ_BUDGET {
            Err(Error::Centeral(
                "Sync history did not finish within 60 seconds. Retry when updates have slowed; a large history may also exceed this limit.".into(),
            ))
        } else {
            Ok(())
        }
    };
    let mut start = 0u64;
    loop {
        check_budget()?;
        let blocks = read(start, REMOTE_LOG_READ_BATCH).await?;
        check_budget()?;
        if blocks.is_empty() {
            break;
        }
        if blocks.len() > REMOTE_LOG_READ_BATCH as usize
            || blocks
                .iter()
                .any(|block| block.len() > MAX_ENTRY_RECORD_BYTES)
        {
            return Err(Error::Centeral(
                "invalid manifest entry log response".into(),
            ));
        }
        let count = blocks.len() as u64;
        for block in blocks {
            apply_record(&mut manifest, &block)?;
        }
        start = start
            .checked_add(count)
            .ok_or_else(|| Error::Centeral("manifest entry log is too large".into()))?;
    }
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Legacy whole-manifest values remain readable without mixing revisions or
/// holding a second full manifest in memory. The private snapshot is verified
/// before its JSON can influence reconciliation or deletion decisions.
async fn read_legacy_manifest(
    client: &(impl managed_data::SyncDataClient + ?Sized),
    manifest_id: &str,
    temporary_dir: &Dir,
) -> Result<Manifest> {
    client.check_local().await.map_err(centeral_error)?;
    let mut snapshot = storage::Temporary::new(temporary_dir)?;
    let mut identity: Option<(String, u64)> = None;
    let mut offset = 0u64;
    loop {
        let page = client
            .kv_get_snapshot_range(
                manifest_id,
                MANIFEST_KEY,
                offset,
                CHUNK_SIZE as u32,
                identity.as_ref().map(|(hash, _)| hash.as_str()),
            )
            .await
            .map_err(centeral_error)?;
        let Some(next_identity) = validate_snapshot_page(
            &page,
            offset,
            identity.as_ref().map(|(hash, size)| (hash.as_str(), *size)),
        )?
        else {
            return Ok(Manifest::default());
        };
        let bytes = page.value.as_ref().expect("validated snapshot page exists");
        client.check_local().await.map_err(centeral_error)?;
        snapshot
            .file
            .as_mut()
            .expect("snapshot is open")
            .write_all(bytes)?;
        offset = offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::Centeral("legacy manifest is too large".into()))?;
        if offset == next_identity.1 {
            return decode_manifest_snapshot(snapshot, &next_identity.0, next_identity.1);
        }
        identity = Some(next_identity);
    }
}

fn validate_snapshot_page(
    page: &centeral_sdk::ValueRange,
    offset: u64,
    expected: Option<(&str, u64)>,
) -> Result<Option<(String, u64)>> {
    let invalid = || Error::Centeral("invalid or changed legacy manifest snapshot".into());
    let Some(bytes) = &page.value else {
        return if offset == 0
            && expected.is_none()
            && page.content_hash.is_none()
            && page.total_size == 0
        {
            Ok(None)
        } else {
            Err(invalid())
        };
    };
    let hash = page.content_hash.as_deref().ok_or_else(invalid)?;
    if !is_hex(hash, 64)
        || page.total_size > i64::MAX as u64
        || offset > page.total_size
        || (offset != 0 && expected.is_none())
        || expected.is_some_and(|(expected_hash, expected_size)| {
            hash != expected_hash || page.total_size != expected_size
        })
        || bytes.len() as u64 != (page.total_size - offset).min(CHUNK_SIZE as u64)
    {
        return Err(invalid());
    }
    Ok(Some((hash.into(), page.total_size)))
}

fn decode_manifest_snapshot(
    mut snapshot: storage::Temporary,
    expected_hash: &str,
    expected_size: u64,
) -> Result<Manifest> {
    let file = snapshot.file.as_mut().expect("snapshot is open");
    file.seek(SeekFrom::Start(0))?;
    let (hash, size) = digest_reader(file)?;
    if hash != expected_hash || size != expected_size {
        return Err(Error::Centeral(
            "legacy manifest snapshot failed content verification".into(),
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    // The decoder requests individual bytes; refill from disk in fixed-size chunks.
    let reader = std::io::BufReader::with_capacity(CHUNK_SIZE, file);
    let manifest = serde_json::from_reader(reader)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn apply_record(manifest: &mut Manifest, bytes: &[u8]) -> Result<()> {
    let EntryRecord { path, entry } = serde_json::from_slice(bytes)?;
    // A singleton has no cross-entry collisions. Even invalid paths have
    // distinct ancestor keys: normalization preserves '/', and each ancestor
    // loses one separator. Validate before considering an obsolete revision.
    validate_path(&path)?;
    validate_entry_metadata(&path, &entry)?;
    let existing = manifest.entries.get(&path);
    if newest_ref(existing, Some(&entry)) != existing {
        manifest.entries.insert(path, entry);
    }
    Ok(())
}

fn apply_upload_layouts(merged: &mut Manifest, remote: &Manifest) -> Result<()> {
    for (path, entry) in &mut merged.entries {
        if entry.deleted || remote.entries.get(path) == Some(&*entry) {
            continue;
        }
        let object_key = format!("{}-{FILE_CHUNK_SIZE}", entry.content_hash);
        if entry.object_key.as_ref() != Some(&object_key) {
            entry.object_key = Some(object_key);
            entry.chunks = chunk_count(entry.size, FILE_CHUNK_SIZE as u64)?;
        }
    }
    Ok(())
}

fn outgoing_records(merged: &Manifest, remote: &Manifest) -> Result<Vec<Vec<u8>>> {
    // Select the diff strategy once. Separate iterators keep the cursor-mode
    // branch out of the point-lookup loop used for small or sparse inputs.
    if merged.entries.len() >= 64 && merged.entries.len() >= remote.entries.len() {
        let mut remote_rows = remote.entries.iter().peekable();
        encode_outgoing_records(merged.entries.iter().filter(|(path, entry)| {
            while remote_rows.peek().is_some_and(|(other, _)| *other < *path) {
                remote_rows.next();
            }
            remote_rows
                .next_if(|(other, _)| *other == *path)
                .map(|(_, previous)| previous)
                != Some(*entry)
        }))
    } else {
        encode_outgoing_records(
            merged
                .entries
                .iter()
                .filter(|(path, entry)| remote.entries.get(*path) != Some(*entry)),
        )
    }
}

fn encode_outgoing_records<'a>(
    entries: impl Iterator<Item = (&'a String, &'a ManifestEntry)>,
) -> Result<Vec<Vec<u8>>> {
    #[derive(Serialize)]
    struct OutgoingRecord<'a> {
        path: &'a str,
        entry: &'a ManifestEntry,
    }

    fn encode(path: &str, entry: &ManifestEntry) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&OutgoingRecord { path, entry })?;
        if bytes.len() > MAX_ENTRY_RECORD_BYTES {
            return Err(Error::Centeral("manifest entry record is too large".into()));
        }
        Ok(bytes)
    }

    let mut records = Vec::new();
    let mut live = Vec::new();
    // Publish old-spelling tombstones before a case-only replacement. Every
    // completed log prefix then remains valid if publication is interrupted.
    for (path, entry) in entries {
        if entry.deleted {
            records.push(encode(path, entry)?);
        } else {
            live.push((path, entry));
        }
    }
    for (path, entry) in live {
        records.push(encode(path, entry)?);
    }
    Ok(records)
}

fn resource_metadata(set: &SyncSet) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("centeralsync.set_id".into(), set.id.clone()),
        ("centeralsync.name".into(), set.name.clone()),
        ("centeralsync.alpha".into(), "true".into()),
    ])
}

fn files_resource(id: &str) -> String {
    format!("sync/{id}/files")
}

fn manifest_resource(id: &str) -> String {
    format!("sync/{id}/manifest")
}

fn entries_resource(id: &str) -> String {
    format!("sync/{id}/entries")
}

// Add context only at the scan boundary; storage and recovery keep their
// existing error variants and the original operating-system error is retained.
fn scan_error(operation: &'static str, path: &str, error: impl Into<Error>) -> Error {
    match error.into() {
        Error::Io(source) => Error::ScanIo {
            operation,
            path: if path.is_empty() {
                ".".into()
            } else {
                path.into()
            },
            source,
        },
        error => error,
    }
}

fn scan_directory(root: &Dir, origin: &str) -> Result<Manifest> {
    let mut manifest = Manifest::default();
    // Lazily allocate at the first file; empty directory trees need no buffer.
    let mut buffer = Vec::new();
    scan_children(root, "", origin, &mut manifest, &mut buffer)?;
    Ok(manifest)
}

fn scan_children(
    dir: &Dir,
    prefix: &str,
    origin: &str,
    manifest: &mut Manifest,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    use cap_fs_ext::DirExt;
    let entries = dir
        .entries()
        .map_err(|error| scan_error("read folder", prefix, error))?;
    for item in entries {
        // An iterator failure has no known child name, so identify its parent.
        let item = item.map_err(|error| scan_error("read folder", prefix, error))?;
        let raw_name = item.file_name();
        let name = raw_name
            .to_str()
            .ok_or_else(|| Error::UnsafePath("non-UTF-8 filename".into()))?;
        if reserved_name(name) {
            continue;
        }
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        validate_path(&path)?;
        let kind = item
            .file_type()
            .map_err(|error| scan_error("inspect entry", &path, error))?;
        if kind.is_symlink() {
            return Err(Error::UnsafePath(path));
        }
        if kind.is_dir() {
            let child = dir
                .open_dir_nofollow(name)
                .map_err(|error| scan_error("open folder", &path, error))?;
            scan_children(&child, &path, origin, manifest, buffer)?;
            continue;
        }
        if !kind.is_file() {
            return Err(Error::UnsafePath(path));
        }
        let mut file =
            storage::read_name(dir, name).map_err(|error| scan_error("read file", &path, error))?;
        let metadata = file
            .metadata()
            .map_err(|error| scan_error("read file information", &path, error))?;
        if buffer.is_empty() {
            buffer.resize(CHUNK_SIZE, 0);
        }
        let (hash, size) = digest_reader_with_buffer(&mut file, buffer)
            .map_err(|error| scan_error("read file", &path, error))?;
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok())
            .map(|duration| {
                duration
                    .as_millis()
                    .try_into()
                    .unwrap_or(i64::MAX as u64)
                    .min(i64::MAX as u64)
            })
            .unwrap_or_default();
        manifest.entries.insert(
            path,
            ManifestEntry {
                object_key: Some(format!("{hash}-{FILE_CHUNK_SIZE}")),
                content_hash: hash,
                size,
                modified_ms,
                deleted: false,
                origin: origin.into(),
                chunks: chunk_count(size, FILE_CHUNK_SIZE as u64)?,
            },
        );
    }
    Ok(())
}

// A completed store can retain these names even after its last attachment is removed.
fn has_native_recovery_records(root: &Dir) -> Result<bool> {
    match root.symlink_metadata("offline-detach.json") {
        Ok(_) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let state = match root.open_dir_nofollow("state") {
        Ok(state) => state,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for entry in state.entries()? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "pending-creations.json" {
            return Ok(true);
        }
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let id = stem
            .strip_prefix("applied-")
            .or_else(|| stem.strip_prefix("recase-"))
            .or_else(|| stem.strip_suffix(".bundle"))
            .unwrap_or(stem);
        if is_hex(id, 32) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_id(id: &str) -> Result<()> {
    if is_hex(id, 32) {
        Ok(())
    } else {
        Err(Error::UnsafePath(format!("invalid sync space ID: {id}")))
    }
}

fn is_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_path(relative: &str) -> Result<()> {
    if relative.is_empty()
        || relative.len() > 4096
        || relative.split('/').any(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            part.is_empty()
                || matches!(part, "." | "..")
                || reserved_name(part)
                || part.ends_with(['.', ' '])
                || part.chars().any(|character| {
                    character.is_control()
                        || matches!(character, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
                })
                // Win32 also reserves the superscript digits 1, 2 and 3 in device names.
                || matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL"
                        | "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³"
                )
                || (stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        })
    {
        return Err(Error::UnsafePath(relative.into()));
    }
    Ok(())
}

fn validate_config(config: &Config) -> Result<()> {
    if !matches!(config.sets_version, 1 | 2)
        || (config.sets_version == 1
            && config
                .sets
                .iter()
                .any(|set| set.mode != SyncMode::SendReceive))
    {
        return Err(Error::Centeral(
            "invalid private attachment-store version".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    for set in &config.sets {
        validate_id(&set.id)?;
        if let Some(account) = &set.account_id {
            validate_account(account)?;
        }
        if !seen.insert(&set.id) {
            return Err(Error::Centeral(
                "duplicate sync space ID in configuration".into(),
            ));
        }
    }
    Ok(())
}

fn chunk_count(size: u64, chunk_size: u64) -> Result<u32> {
    let count = size.div_ceil(chunk_size).max(1);
    if count > i32::MAX as u64 {
        return Err(Error::Centeral("file exceeds supported chunk count".into()));
    }
    count
        .try_into()
        .map_err(|_| Error::Centeral("file exceeds supported chunk count".into()))
}

fn entry_chunk_size(entry: &ManifestEntry) -> Result<u64> {
    match &entry.object_key {
        None => Ok(LEGACY_CHUNK_SIZE),
        Some(key) => {
            let (hash, size) = key
                .split_once('-')
                .ok_or_else(|| Error::Centeral("invalid object key".into()))?;
            if hash != entry.content_hash || !matches!(size, "32768" | "524288") {
                return Err(Error::Centeral("invalid object key".into()));
            }
            size.parse()
                .map_err(|_| Error::Centeral("invalid chunk size".into()))
        }
    }
}

fn validate_entry_metadata(path: &str, entry: &ManifestEntry) -> Result<()> {
    if entry.origin.is_empty()
        || entry.origin.len() > 128
        || !entry
            .origin
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || entry.modified_ms > i64::MAX as u64
        || entry.size > i64::MAX as u64
    {
        return Err(Error::Centeral(format!("invalid metadata for {path}")));
    }
    if entry.deleted {
        if !entry.content_hash.is_empty()
            || entry.size != 0
            || entry.chunks != 0
            || entry.object_key.is_some()
        {
            return Err(Error::Centeral(format!(
                "invalid deletion metadata for {path}"
            )));
        }
    } else if !is_hex(&entry.content_hash, 64)
        || entry.chunks != chunk_count(entry.size, entry_chunk_size(entry)?)?
    {
        return Err(Error::Centeral(format!("invalid file metadata for {path}")));
    }
    Ok(())
}

fn validate_manifest(manifest: &Manifest) -> Result<()> {
    recase::parent_spellings(manifest)?;
    let mut live_names = BTreeSet::new();
    for (path, entry) in &manifest.entries {
        validate_path(path)?;
        // Rename history may retain several deleted spellings, but only one
        // live entry may own a portable filesystem identity.
        if !entry.deleted && !live_names.insert(portable_identity(path)) {
            return Err(Error::UnsafePath(format!("case-colliding paths: {path}")));
        }
        validate_entry_metadata(path, entry)?;
    }
    // All entries passed validation; reuse the complete normalized live-name
    // index for hierarchy checks without changing their position in the order.
    for path in &live_names {
        let mut prefix = path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if live_names.contains(parent) {
                return Err(Error::UnsafePath(format!(
                    "file and directory collide: {path}"
                )));
            }
            prefix = parent;
        }
    }
    Ok(())
}

// Keep structural history readable so an old long name can be renamed or deleted.
// Apply the portable filename budget only to the selected live result of a merge.
fn validate_live_path_lengths(manifest: &Manifest) -> Result<()> {
    for (path, entry) in &manifest.entries {
        if entry.deleted {
            continue;
        }
        if let Some(component) = path.split('/').find(|component| component.len() > 255) {
            return Err(Error::NameTooLong {
                path: path.clone(),
                component: component.into(),
            });
        }
    }
    Ok(())
}

fn digest_reader(reader: &mut impl Read) -> Result<(String, u64)> {
    digest_reader_with_buffer(reader, &mut vec![0; CHUNK_SIZE])
}

fn digest_reader_with_buffer(reader: &mut impl Read, buffer: &mut [u8]) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    loop {
        let count = reader.read(buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| Error::Centeral("file is too large".into()))?;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

// Filename identities must agree with the pinned Android ICU data.
// Casing is bundled; normalization-table updates require cross-platform review.
const _: () = {
    let (major, minor, patch) = unicode_normalization::UNICODE_VERSION;
    assert!(
        major == 17 && minor == 0 && patch == 0,
        "portable filename normalization requires Unicode 17.0.0"
    );
};

fn portable_identity(path: &str) -> String {
    // ASCII is already NFC and can be lowercased without normalization.
    if path.is_ascii() {
        return path.to_ascii_lowercase();
    }
    // Per-character lowercase maps capital sigma to sigma in every context,
    // preserving a literal final sigma as a distinct portable spelling.
    let mut identity = String::with_capacity(path.len());
    for character in path.nfc() {
        unicode17_lowercase::push_lowercase(character, &mut identity);
    }
    identity
}

fn reserved_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == ".centeralsync" || name.starts_with(".centeralsync-")
}

// Verification scratch belongs to one sync run. Allocate only when a file is
// actually hashed; reuse it for snapshots, metadata checks and claimed originals.
#[derive(Default)]
struct FileVerification {
    buffer: Vec<u8>,
}

impl FileVerification {
    fn digest_reader(&mut self, reader: &mut impl Read) -> Result<(String, u64)> {
        if self.buffer.is_empty() {
            self.buffer.resize(CHUNK_SIZE, 0);
        }
        digest_reader_with_buffer(reader, &mut self.buffer)
    }

    fn verify_current(
        &mut self,
        root: &Dir,
        path: &str,
        expected: Option<&ManifestEntry>,
    ) -> Result<()> {
        let current = match storage::read(root, path) {
            Ok(mut file) => Some(self.digest_reader(&mut file)?),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let expected = expected
            .filter(|entry| !entry.deleted)
            .map(|entry| (entry.content_hash.clone(), entry.size));
        if current != expected {
            return Err(Error::Centeral(format!(
                "local file changed during synchronization: {path}; retry to reconcile"
            )));
        }
        Ok(())
    }

    fn verified_snapshot(
        &mut self,
        root: &Dir,
        path: &str,
        expected: &ManifestEntry,
        temporary_dir: &Dir,
    ) -> Result<cap_std::fs::File> {
        let mut source = storage::read(root, path)?;
        let mut file = storage::upload_snapshot_file(temporary_dir)?;
        std::io::copy(&mut source, &mut file)?;
        file.seek(SeekFrom::Start(0))?;
        let (hash, size) = self.digest_reader(&mut file)?;
        if hash != expected.content_hash || size != expected.size {
            return Err(Error::Centeral(format!(
                "local file changed during synchronization: {path}; retry to reconcile"
            )));
        }
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    fn preserve_current_with(
        &mut self,
        root: &Dir,
        path: &str,
        expected: Option<&ManifestEntry>,
        before_move: impl FnOnce(&storage::Claim) -> Result<()>,
    ) -> Result<Option<storage::Claim>> {
        self.preserve_current_by(root, path, expected, |parent, name, prefix| {
            storage::claim_with(parent, name, prefix, false, before_move)
        })
    }

    fn preserve_current_by(
        &mut self,
        root: &Dir,
        path: &str,
        expected: Option<&ManifestEntry>,
        claim_file: impl FnOnce(&Dir, &str, &str) -> Result<storage::Claim>,
    ) -> Result<Option<storage::Claim>> {
        self.verify_current(root, path, expected)?;
        let Some(expected) = expected.filter(|entry| !entry.deleted) else {
            return Ok(None);
        };
        let (parent, name) = storage::parent(root, path, false)?;
        let prefix = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let claim = claim_file(&parent, &name, prefix)?;
        let verified = storage::read_name(&claim.dir, &name)
            .and_then(|mut file| self.digest_reader(&mut file));
        if verified
            .as_ref()
            .is_ok_and(|(hash, size)| hash == &expected.content_hash && *size == expected.size)
        {
            return Ok(Some(claim));
        }
        let restored = claim.restore(&parent);
        Err(Error::Preserved {
            message: format!(
                "local file changed while claiming {path} (restore: {:?})",
                restored.err()
            ),
            location: claim.location,
        })
    }

    fn prepare_target_with(
        &mut self,
        root: &Dir,
        path: &str,
        expected: Option<&ManifestEntry>,
        before_move: impl FnOnce(&storage::Claim) -> Result<()>,
    ) -> Result<Option<storage::Claim>> {
        use cap_fs_ext::DirExt;
        if expected.is_none_or(|entry| entry.deleted) {
            let (parent, name) = storage::parent(root, path, false)?;
            match parent.symlink_metadata(&name) {
                Ok(metadata) if metadata.is_dir() => {
                    let dir = parent.open_dir_nofollow(&name)?;
                    require_recovery_only(&dir, path)?;
                    drop(dir);
                    let prefix = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                    let claim = storage::claim_with(&parent, &name, prefix, true, before_move)?;
                    let claimed =
                        claim
                            .dir
                            .open_dir_nofollow(&name)
                            .map_err(|error| Error::Preserved {
                                message: format!("cannot inspect claimed directory: {error}"),
                                location: claim.location.clone(),
                            })?;
                    if let Err(error) = require_recovery_only(&claimed, path) {
                        return Err(Error::Preserved {
                            message: format!("directory changed during synchronization: {error}"),
                            location: claim.location,
                        });
                    }
                    return Ok(Some(claim));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.preserve_current_with(root, path, expected, before_move)
    }
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

async fn upload_file(
    client: &(impl managed_data::SyncDataClient + ?Sized),
    resource_id: &str,
    path: &str,
    snapshot: &mut impl Read,
    entry: &ManifestEntry,
    observation: &mut RunObservation<'_>,
) -> Result<()> {
    let chunk_size = entry_chunk_size(entry)?;
    observation.start_file(path, SyncFileDirection::Upload, entry.size);
    for index in 0..entry.chunks {
        let size = entry
            .size
            .saturating_sub(u64::from(index) * chunk_size)
            .min(chunk_size) as usize;
        let mut bytes = vec![0; size];
        snapshot.read_exact(&mut bytes)?;
        client
            .file_put(resource_id, &chunk_path(path, entry, index), bytes)
            .await
            .map_err(centeral_error)?;
        observation.transferred(size as u64);
    }
    observation.clear_file();
    Ok(())
}

struct DownloadProgress<'a> {
    local: Option<&'a ManifestEntry>,
    baseline: Option<&'a ManifestEntry>,
    journal: &'a mut applied::Progress,
    verification: &'a mut FileVerification,
}

async fn download_file_recorded(
    client: &(impl managed_data::SyncDataClient + ?Sized),
    resource_id: &str,
    path: &str,
    entry: &ManifestEntry,
    root: &Dir,
    progress: DownloadProgress<'_>,
    observation: &mut RunObservation<'_>,
) -> Result<Option<String>> {
    client.check_local().await.map_err(centeral_error)?;
    let (parent, name) = storage::parent(root, path, true)?;
    let mut temporary = storage::Temporary::new(&parent)?;
    let mut hasher = Sha256::new();
    let chunk_size = entry_chunk_size(entry)?;
    observation.start_file(path, SyncFileDirection::Download, entry.size);
    for index in 0..entry.chunks {
        let chunk = client
            .file_get(resource_id, &chunk_path(path, entry, index))
            .await
            .map_err(centeral_error)?
            .ok_or_else(|| Error::FolderContentUnavailable { path: path.into() })?;
        let expected_size = entry
            .size
            .saturating_sub(u64::from(index) * chunk_size)
            .min(chunk_size);
        if chunk.len() as u64 != expected_size {
            return Err(Error::Centeral(format!(
                "remote chunk has incorrect size: {path}"
            )));
        }
        client.check_local().await.map_err(centeral_error)?;
        hasher.update(&chunk);
        temporary
            .file
            .as_mut()
            .expect("download is open")
            .write_all(&chunk)?;
        observation.transferred(chunk.len() as u64);
    }
    observation.applying_file();
    if hex::encode(hasher.finalize()) != entry.content_hash {
        return Err(Error::Centeral(format!(
            "content verification failed for {path}"
        )));
    }
    client.check_local().await.map_err(centeral_error)?;
    publish_download_recorded(temporary, &parent, &name, path, entry, root, progress)
}

fn check_download_binding(
    root: &Dir,
    path: &str,
    parent: &Dir,
    publication: Option<(u64, u64)>,
) -> Result<()> {
    let expected = parent.dir_metadata()?;
    let (current, name) = storage::parent(root, path, false)?;
    let observed = current.dir_metadata()?;
    if (observed.dev(), observed.ino()) != (expected.dev(), expected.ino()) {
        return Err(Error::Centeral(
            "download parent directory changed during synchronization".into(),
        ));
    }
    if let Some(publication) = publication {
        let observed = current.symlink_metadata(&name)?;
        if !observed.is_file() || (observed.dev(), observed.ino()) != publication {
            return Err(Error::Centeral(
                "download destination changed before its publication was recorded".into(),
            ));
        }
    }
    Ok(())
}

fn publish_download_recorded(
    temporary: storage::Temporary,
    parent: &Dir,
    name: &str,
    path: &str,
    entry: &ManifestEntry,
    root: &Dir,
    progress: DownloadProgress<'_>,
) -> Result<Option<String>> {
    #[cfg(test)]
    let mut temporary = temporary;
    #[cfg(test)]
    let after_begin = temporary.publication_after_begin.take();
    #[cfg(test)]
    let after_publish = temporary.publication_after_publish.take();

    temporary.check_publication_support()?;
    // A content-sync error must leave no pending mutation or claimed original.
    let mut temporary = temporary.prepare_publication()?;
    let parent_identity = parent.dir_metadata()?;
    let binding_error = |error: Error, retained: String| {
        Error::Centeral(format!(
            "cannot record download for {path}: {error}; downloaded bytes retained as {retained} \
             in the original directory (device {}, inode {}); its current path is unverified",
            parent_identity.dev(),
            parent_identity.ino(),
        ))
    };
    if let Err(error) = check_download_binding(root, path, parent, None) {
        return Err(match temporary.discard_unpublished() {
            Ok(()) => Error::Centeral(format!(
                "cannot record download for {path}: {error}; uncommitted download removed; retry to reconcile"
            )),
            Err((name, cleanup)) => Error::Centeral(format!(
                "cannot record download for {path}: {error}; cleanup of uncommitted staging name {name} in original directory (device {}, inode {}) was refused: {cleanup}; its current binding is unverified",
                parent_identity.dev(),
                parent_identity.ino(),
            )),
        });
    }
    let publication = temporary.metadata()?;
    let publication_identity = (publication.dev(), publication.ino());
    progress.journal.begin(
        root,
        path,
        path,
        progress.baseline,
        entry,
        Some(publication),
    )?;
    #[cfg(test)]
    if let Some(after_begin) = after_begin {
        after_begin();
    }
    if let Err(error) = check_download_binding(root, path, parent, None) {
        return Err(binding_error(error, temporary.retain()));
    }
    // Claim and publication must use the same held parent, even if its name moves.
    let claim = progress
        .verification
        .prepare_target_with(parent, name, progress.local, |claim| {
            progress.journal.backup(claim)
        });
    // Check both success and error paths before attributing a recovery location.
    if let Err(error) = check_download_binding(root, path, parent, None) {
        return Err(binding_error(error, temporary.retain()));
    }
    let prefix = path.rsplit_once('/').map_or("", |(prefix, _)| prefix);
    let qualify = |location: String| {
        if prefix.is_empty() {
            location
        } else {
            format!("{prefix}/{location}")
        }
    };
    let claim = claim
        .map_err(|error| match error {
            Error::Preserved { message, location } => Error::Preserved {
                message,
                location: qualify(location),
            },
            error => error,
        })?
        .map(|mut claim| {
            claim.location = qualify(claim.location);
            claim
        });
    let published = temporary.publish(name);
    #[cfg(test)]
    if let Some(after_publish) = after_publish {
        after_publish();
    }
    // A directory-sync error may follow a successful hard link. Recheck before
    // restoring or reporting a path, including when publication returned Err.
    if let Err(error) = check_download_binding(root, path, parent, None) {
        return Err(binding_error(error, temporary.retain()));
    }
    if let Err(error) = published {
        if let Some(claim) = &claim {
            let restored = claim.restore(parent);
            return Err(Error::Preserved {
                message: format!(
                    "cannot publish {path}: {error} (restore: {:?})",
                    restored.err()
                ),
                location: claim.location.clone(),
            });
        }
        return Err(error);
    }
    // This is an identity observation, not a namespace lock. If the binding
    // changed, leave Begin pending and retain the completed staging link.
    if let Err(error) = check_download_binding(root, path, parent, Some(publication_identity)) {
        return Err(binding_error(error, temporary.retain()));
    }
    if let Err(error) = progress.journal.commit() {
        return Err(match &claim {
            Some(claim) => Error::Preserved {
                message: error.to_string(),
                location: claim.location.clone(),
            },
            None => error,
        });
    }
    Ok(claim.map(|claim| claim.location))
}

#[cfg(test)]
fn preserve_current(
    root: &Dir,
    path: &str,
    expected: Option<&ManifestEntry>,
) -> Result<Option<storage::Claim>> {
    FileVerification::default().preserve_current_with(root, path, expected, |_| Ok(()))
}

#[cfg(test)]
fn prepare_target(
    root: &Dir,
    path: &str,
    expected: Option<&ManifestEntry>,
) -> Result<Option<storage::Claim>> {
    FileVerification::default().prepare_target_with(root, path, expected, |_| Ok(()))
}

fn require_recovery_only(dir: &Dir, path: &str) -> Result<()> {
    for child in dir.entries()? {
        let child = child?;
        let name = child.file_name();
        if !name.to_str().is_some_and(reserved_name) {
            return Err(Error::Centeral(format!(
                "directory contains local content that must be preserved: {path}"
            )));
        }
    }
    Ok(())
}

fn chunk_path(path: &str, entry: &ManifestEntry, index: u32) -> String {
    format!(
        ".centeralsync/objects/{}/{index:08}",
        entry
            .object_key
            .clone()
            .unwrap_or_else(|| digest(path.as_bytes()))
    )
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| {
            duration
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX as u64)
                .min(i64::MAX as u64)
        })
        .unwrap_or_default()
}

fn fallback_name(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        format!("Sync {}", &hex::encode(rand::random::<[u8; 4]>())[..6])
    } else {
        value.into()
    }
}

impl From<centeral_sdk::Error> for Error {
    fn from(error: centeral_sdk::Error) -> Self {
        match error {
            centeral_sdk::Error::Io(source) => Self::CenteralRequestIo(source),
            error => Self::Centeral(error.to_string()),
        }
    }
}

fn centeral_error(error: centeral_sdk::Error) -> Error {
    error.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    mod portable_identity_equivalence {
        use super::*;

        // Pre-R122 algorithm using the running compiler's Unicode data.
        // This is a differential control, not the Unicode 17 oracle.
        fn compiler_portable_identity(path: &str) -> String {
            // Avoid contextual final-sigma lowercase for capital sigma while preserving
            // a literal final sigma as a distinct portable spelling.
            path.nfc()
                .map(|character| if character == 'Σ' { 'σ' } else { character })
                .collect::<String>()
                .to_lowercase()
        }

        #[test]
        fn unicode17_aliases_match_android_contract() {
            for (first, second, identity) in [
                ("\u{1c89}", "\u{1c8a}", "\u{1c8a}"),
                ("\u{105d2}\u{307}", "\u{105c9}", "\u{105c9}"),
            ] {
                validate_path(first).unwrap();
                validate_path(second).unwrap();
                assert_eq!(portable_identity(first), identity);
                assert_eq!(portable_identity(second), identity);
                let entry = valid_entry(b"content", 1, "beef");
                for (left, right) in [
                    (first.into(), second.into()),
                    (format!("{first}/a"), format!("{second}/b")),
                    (first.into(), format!("{second}/child")),
                ] {
                    let manifest = Manifest {
                        entries: BTreeMap::from([(left, entry.clone()), (right, entry.clone())]),
                    };
                    assert!(matches!(
                        validate_manifest(&manifest),
                        Err(Error::UnsafePath(_))
                    ));
                }
                let mut deleted = entry.clone();
                deleted.deleted = true;
                deleted.content_hash.clear();
                deleted.size = 0;
                deleted.chunks = 0;
                deleted.object_key = None;
                for (old, live) in [(first, second), (second, first)] {
                    let history = Manifest {
                        entries: BTreeMap::from([
                            (old.into(), deleted.clone()),
                            (live.into(), entry.clone()),
                        ]),
                    };
                    validate_manifest(&history).unwrap();
                }
            }
        }

        #[test]
        fn unicode17_collision_checks_preserve_validation_order() {
            for (first, second) in [("\u{1c89}", "\u{1c8a}"), ("\u{105d2}\u{307}", "\u{105c9}")] {
                let entry = valid_entry(b"content", 1, "beef");
                let mut manifest = Manifest {
                    entries: BTreeMap::from([
                        (first.into(), entry.clone()),
                        (second.into(), entry.clone()),
                    ]),
                };
                // On the later key, the duplicate identity wins over invalid metadata.
                let (last, malformed) = manifest.entries.last_key_value().unwrap();
                let last = last.clone();
                let mut malformed = malformed.clone();
                malformed.content_hash.clear();
                manifest.entries.insert(last.clone(), malformed);
                assert!(
                    matches!(validate_manifest(&manifest), Err(Error::UnsafePath(path))
                    if path == format!("case-colliding paths: {last}"))
                );
                // Parent spelling checks still precede even the first entry's metadata.
                manifest.entries.clear();
                let mut malformed = entry.clone();
                malformed.content_hash.clear();
                manifest.entries.insert("A".into(), malformed);
                manifest.entries.insert(format!("{first}/a"), entry.clone());
                manifest.entries.insert(format!("{second}/b"), entry);
                assert!(
                    matches!(validate_manifest(&manifest), Err(Error::UnsafePath(path))
                    if path.starts_with("case-colliding directory paths:"))
                );
            }
        }

        #[test]
        fn every_unicode_scalar_matches_unicode17_lowercase_digest() {
            // Independently derived from the two pinned UCD files. Each scalar in order
            // contributes input u32be, output UTF-8 byte length u32be, then output bytes.
            let mut digest = Sha256::new();
            let mut output = String::new();
            for character in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
                output.clear();
                unicode17_lowercase::push_lowercase(character, &mut output);
                digest.update(u32::from(character).to_be_bytes());
                digest.update(u32::try_from(output.len()).unwrap().to_be_bytes());
                digest.update(output.as_bytes());
            }
            assert_eq!(
                hex::encode(digest.finalize()),
                "70cddf5bab4897f1feafa7e59e0a58d2b04c19e59704fad9a6c857ed14a3a104"
            );
        }

        #[test]
        #[ignore = "set CENTERALSYNC_ANDROID_UNICODE17_ORACLE to the qualified Android output"]
        fn android_unicode17_production_oracle_matches() {
            // Actual ICU 78.3 production output for every scalar, 35^3 contextual
            // combinations, and six combining/context boundary cases.
            let bytes = std::fs::read(
                std::env::var_os("CENTERALSYNC_ANDROID_UNICODE17_ORACLE")
                    .expect("qualified Android Unicode 17 output"),
            )
            .unwrap();
            assert_eq!(
                hex::encode(Sha256::digest(&bytes)),
                "3eb380666e4e30ef0483a56f79f1a436b57db033d1a02750adf4fb4ec9c1f0f8"
            );
            let mut remaining = bytes
                .strip_prefix(b"CENTERAL-UNICODE17-ORACLE-1\n")
                .unwrap();
            fn field<'a>(remaining: &mut &'a [u8]) -> &'a str {
                let (length, tail) = remaining.split_at(4);
                let length = u32::from_be_bytes(length.try_into().unwrap()) as usize;
                let (value, tail) = tail.split_at(length);
                *remaining = tail;
                std::str::from_utf8(value).unwrap()
            }
            let mut count = 0;
            while !remaining.is_empty() {
                let input = field(&mut remaining);
                let expected = field(&mut remaining);
                assert_eq!(portable_identity(input), expected, "{input:?}");
                count += 1;
            }
            assert_eq!(count, 1_154_945);
        }

        // Rust 1.100's Unicode 18 additions, compared with the pinned UCD 17 files.
        // https://raw.githubusercontent.com/rust-lang/rust/1.100.0/library/core/src/unicode/unicode_data.rs
        // Source SHA-256 9692ec169af342bf65627e1140be0e06475c9bd9e2f02828cbdbae161a08c3fe
        const UNICODE18_ADDITIONS: &[(char, char)] = &[
            ('\u{a7dd}', '\u{277}'),
            ('\u{a7e2}', '\u{27c}'),
            ('\u{ab6c}', '\u{ab4b}'),
            ('\u{ab6d}', '\u{ab4c}'),
            ('\u{1df40}', '\u{1df41}'),
            ('\u{1df48}', '\u{1df49}'),
            ('\u{1df4a}', '\u{1df4b}'),
            ('\u{1df4d}', '\u{1df4e}'),
            ('\u{1df51}', '\u{1df52}'),
            ('\u{1df68}', '\u{1df69}'),
            ('\u{1df6a}', '\u{1df6b}'),
            ('\u{1df6c}', '\u{1df6d}'),
            ('\u{1df6e}', '\u{1df6f}'),
            ('\u{1df72}', '\u{1df73}'),
            ('\u{1df74}', '\u{1df75}'),
            ('\u{1df76}', '\u{1df77}'),
            ('\u{1df78}', '\u{1df79}'),
            ('\u{1df7a}', '\u{1df7b}'),
            ('\u{1df7c}', '\u{1df7d}'),
            ('\u{1df7e}', '\u{1df7f}'),
        ];

        #[test]
        fn unicode18_additions_remain_distinct_in_unicode17_manifests() {
            let entry = valid_entry(b"content", 1, "beef");
            for &(upper, lower) in UNICODE18_ADDITIONS {
                assert_eq!(portable_identity(&upper.to_string()), upper.to_string());
                assert_eq!(portable_identity(&lower.to_string()), lower.to_string());
                assert_eq!(
                    portable_identity(&format!("{upper}/ΟΣ/İ")),
                    format!("{upper}/οσ/i\u{307}")
                );
                for (first, second) in [
                    (upper.to_string(), lower.to_string()),
                    (format!("{upper}/a"), format!("{lower}/b")),
                    (upper.to_string(), format!("{lower}/child")),
                ] {
                    validate_manifest(&Manifest {
                        entries: BTreeMap::from([(first, entry.clone()), (second, entry.clone())]),
                    })
                    .unwrap();
                }
            }
        }

        // Qualification oracle parses the original records, independently of the compressed table.
        fn unicode17_ucd_lowercase() -> BTreeMap<char, String> {
            let directory = PathBuf::from(
                std::env::var_os("CENTERALSYNC_UNICODE17_UCD")
                    .expect("directory containing pinned UCD files"),
            );
            let mut mappings = BTreeMap::new();
            for (name, checksum) in [
                (
                    "UnicodeData.txt",
                    "2e1efc1dcb59c575eedf5ccae60f95229f706ee6d031835247d843c11d96470c",
                ),
                (
                    "SpecialCasing.txt",
                    "efc25faf19de21b92c1194c111c932e03d2a5eaf18194e33f1156e96de4c9588",
                ),
            ] {
                let text = std::fs::read_to_string(directory.join(name)).unwrap();
                assert_eq!(
                    hex::encode(Sha256::digest(text.as_bytes())),
                    checksum,
                    "{name}"
                );
                for line in text.lines() {
                    let line = line.split('#').next().unwrap().trim();
                    if line.is_empty() {
                        continue;
                    }
                    let fields: Vec<_> = line.split(';').map(str::trim).collect();
                    let lower = if name == "UnicodeData.txt" {
                        fields[13]
                    } else if fields[4].is_empty() {
                        fields[1]
                    } else {
                        continue; // Locale rules and Final_Sigma are inapplicable after the pre-map.
                    };
                    if lower.is_empty() {
                        continue;
                    }
                    let character =
                        char::from_u32(u32::from_str_radix(fields[0], 16).unwrap()).unwrap();
                    let lower = lower
                        .split_whitespace()
                        .map(|scalar| {
                            char::from_u32(u32::from_str_radix(scalar, 16).unwrap()).unwrap()
                        })
                        .collect::<String>();
                    mappings.insert(character, lower);
                }
            }
            mappings.retain(|character, lower| lower != &character.to_string());
            assert_eq!(mappings.len(), 1488);
            mappings
        }

        #[test]
        #[ignore = "set CENTERALSYNC_UNICODE17_UCD to the pinned Unicode 17 source directory"]
        fn unicode17_ucd_qualifies_all_scalars_and_compiler_delta() {
            let mappings = unicode17_ucd_lowercase();
            let mut compiler_delta = Vec::new();
            let mut identity_digest = Sha256::new();
            for character in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
                let input = character.to_string();
                let expected = mappings.get(&character).unwrap_or(&input);
                let mut lowercase = String::new();
                unicode17_lowercase::push_lowercase(character, &mut lowercase);
                assert_eq!(&lowercase, expected, "U+{:04X}", u32::from(character));

                let mut identity = String::new();
                for normalized in input.nfc() {
                    if let Some(lower) = mappings.get(&normalized) {
                        identity.push_str(lower);
                    } else {
                        identity.push(normalized);
                    }
                }
                let actual = portable_identity(&input);
                assert_eq!(
                    actual,
                    identity,
                    "NFC identity U+{:04X}",
                    u32::from(character)
                );
                identity_digest.update(u32::from(character).to_be_bytes());
                identity_digest.update(u32::try_from(actual.len()).unwrap().to_be_bytes());
                identity_digest.update(actual.as_bytes());
                let compiler = compiler_portable_identity(&input);
                if compiler != identity {
                    compiler_delta.push((character, identity, compiler));
                }
            }
            println!(
                "unicode17_identity_scalar_sha256={} compiler_unicode_version={:?} delta={compiler_delta:?}",
                hex::encode(identity_digest.finalize()),
                char::UNICODE_VERSION
            );
            if char::UNICODE_VERSION == (18, 0, 0) {
                let expected: Vec<_> = UNICODE18_ADDITIONS
                    .iter()
                    .map(|&(upper, lower)| (upper, upper.to_string(), lower.to_string()))
                    .collect();
                assert_eq!(compiler_delta, expected);
            }
        }

        #[test]
        fn established_sequences_match_compiler_identity() {
            // Include cased/uncased neighbors, case-ignorable marks, reordered
            // combining sequences, Hangul composition and non-path scalar data.
            let pieces = [
                "",
                "A",
                "a",
                "Σ",
                "σ",
                "ς",
                "İ",
                "I",
                "ı",
                "\u{301}",
                "\u{307}",
                "\u{323}",
                "\u{345}",
                "\u{200d}",
                "'",
                "\u{1100}",
                "\u{1161}",
                "\u{11a8}",
                "가",
                "\0",
                "/",
                "\\",
                "\u{2044}",
                "\u{2215}",
                "\u{ff0f}",
                "ß",
                "ẞ",
                "\u{10400}",
                "K",
            ];
            for first in pieces {
                for middle in pieces {
                    for last in pieces {
                        let path = format!("{first}{middle}{last}");
                        assert_eq!(
                            portable_identity(&path),
                            compiler_portable_identity(&path),
                            "{path:?}"
                        );
                    }
                }
            }
            for path in [
                "AΣ\u{301}\u{200d}'",
                "AΣ\u{301}\u{200d}'A",
                "A\u{301}\u{200d}'Σ",
                "A\u{301}\u{200d}'ΣA",
                "Σ\u{323}\u{301}/İ\u{323}\u{301}/J\u{30c}",
                "Cafe\u{301}/\u{1100}\u{1161}\u{11a8}/ΟΣ\0ς",
            ] {
                assert_eq!(
                    portable_identity(path),
                    compiler_portable_identity(path),
                    "{path:?}"
                );
            }
        }

        #[test]
        fn normalization_expansions_and_distinct_spellings_are_preserved() {
            for (path, expected) in [
                ("", ""),
                (
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZ/0123456789._-",
                    "abcdefghijklmnopqrstuvwxyz/0123456789._-",
                ),
                ("ΟΣ", "οσ"),
                ("ος", "ος"),
                ("οσ", "οσ"),
                ("AΣ\u{301}", "aσ\u{301}"),
                ("AΣ\u{301}A", "aσ\u{301}a"),
                ("İ", "i\u{307}"),
                ("I\u{307}", "i\u{307}"),
                ("I/ı", "i/ı"),
                ("CAFÉ/Cafe\u{301}.TXT", "café/café.txt"),
                // Uppercase J + caron has no NFC composition. Lowercase j +
                // caron does: normalization must precede casing, not follow it.
                ("J\u{30c}", "j\u{30c}"),
                ("\u{1100}\u{1161}\u{11a8}/A", "각/a"),
                ("K/Å", "k/å"),
                ("ẞ/ß/SS", "ß/ß/ss"),
                ("Ａ/／", "ａ/／"),
                ("A\0B/Σ\0ς", "a\0b/σ\0ς"),
                ("A/B\\C∕D⁄E／F", "a/b\\c∕d⁄e／f"),
            ] {
                assert_eq!(compiler_portable_identity(path), expected, "{path:?}");
                assert_eq!(portable_identity(path), expected, "{path:?}");
            }
            for (first, second) in [
                ("οσ", "ος"),
                ("ß", "ss"),
                ("A/B", "A∕B"),
                ("A/B", "A⁄B"),
                ("A/B", "A／B"),
                ("A", "Ａ"),
            ] {
                assert_ne!(portable_identity(first), portable_identity(second));
            }
        }
    }

    mod manifest_name_index {
        use super::*;

        type Validator = fn(&Manifest) -> Result<()>;

        fn sample_entry(path: &str, revision: u64, deleted: bool) -> ManifestEntry {
            let mut entry = valid_entry(path.as_bytes(), revision, "beef");
            if deleted {
                entry.content_hash.clear();
                entry.size = 0;
                entry.deleted = true;
                entry.chunks = 0;
                entry.object_key = None;
            }
            entry
        }

        fn named_entries(rows: &[(&str, bool)]) -> Manifest {
            Manifest {
                entries: rows
                    .iter()
                    .map(|(path, deleted)| ((*path).into(), sample_entry(path, 7, *deleted)))
                    .collect(),
            }
        }

        fn assert_validation(manifest: &Manifest, expected: std::result::Result<(), (&str, &str)>) {
            for validate in [frozen_validate_manifest as Validator, validate_manifest] {
                let actual = validate(manifest).map_err(|error| match error {
                    Error::UnsafePath(message) => ("UnsafePath", message),
                    Error::Centeral(message) => ("Centeral", message),
                    other => panic!("unexpected validator error: {other}"),
                });
                assert_eq!(
                    actual,
                    expected.map_err(|(kind, message)| (kind, message.to_owned()))
                );
            }
        }

        #[test]
        fn live_name_index_preserves_unicode_and_tombstone_semantics() {
            for rows in [
                &[][..],
                &[("資料/本文.txt", false), ("notes/café.txt", false)][..],
                &[("cafe\u{301}.txt", false), ("café.txt", true)][..],
                &[
                    ("Cafe\u{301}.txt", true),
                    ("Café.txt", true),
                    ("café.txt", false),
                ][..],
                &[("docs", true), ("docs/readme.txt", false)][..],
                &[("docs", false), ("docs/old.txt", true)][..],
                &[
                    ("docs/notes/a.txt", false),
                    ("docs/notes/b.txt", false),
                    ("photos/2024/資料.txt", false),
                ][..],
            ] {
                assert_validation(&named_entries(rows), Ok(()));
            }
            assert_validation(
                &named_entries(&[("cafe\u{301}.txt", false), ("café.txt", false)]),
                Err(("UnsafePath", "case-colliding paths: café.txt")),
            );
            assert_validation(
                &named_entries(&[("Notes.txt", false), ("notes.txt", false)]),
                Err(("UnsafePath", "case-colliding paths: notes.txt")),
            );
        }

        #[test]
        fn live_name_index_preserves_parent_collision_order() {
            assert_validation(
                &named_entries(&[("archive", false), ("archive/notes/todo.txt", false)]),
                Err((
                    "UnsafePath",
                    "file and directory collide: archive/notes/todo.txt",
                )),
            );
            assert_validation(
                &named_entries(&[("Archive", false), ("archive/readme.txt", false)]),
                Err((
                    "UnsafePath",
                    "file and directory collide: archive/readme.txt",
                )),
            );
            // Raw BTreeMap order starts with Z, but the completed normalized
            // name index must still report the a hierarchy's collision first.
            assert_validation(
                &named_entries(&[
                    ("Z", false),
                    ("Z/child.txt", false),
                    ("a", false),
                    ("a/child.txt", false),
                ]),
                Err(("UnsafePath", "file and directory collide: a/child.txt")),
            );
        }

        #[test]
        fn live_name_index_preserves_validation_error_precedence() {
            let mut manifest = named_entries(&[("docs", false), ("docs/readme.txt", false)]);
            manifest
                .entries
                .get_mut("docs/readme.txt")
                .unwrap()
                .origin
                .clear();
            assert_validation(
                &manifest,
                Err(("Centeral", "invalid metadata for docs/readme.txt")),
            );

            let mut manifest = named_entries(&[
                ("A.txt", false),
                ("cafe\u{301}.txt", false),
                ("café.txt", false),
            ]);
            manifest.entries.get_mut("A.txt").unwrap().origin.clear();
            assert_validation(&manifest, Err(("Centeral", "invalid metadata for A.txt")));

            let mut manifest = named_entries(&[("cafe\u{301}.txt", false), ("café.txt", false)]);
            manifest.entries.get_mut("café.txt").unwrap().origin.clear();
            assert_validation(
                &manifest,
                Err(("UnsafePath", "case-colliding paths: café.txt")),
            );

            let mut manifest = named_entries(&[
                ("a", false),
                ("a/child.txt", false),
                ("z-removed.txt", true),
            ]);
            manifest
                .entries
                .get_mut("z-removed.txt")
                .unwrap()
                .content_hash = "0".repeat(64);
            assert_validation(
                &manifest,
                Err(("Centeral", "invalid deletion metadata for z-removed.txt")),
            );

            // Parent-spelling validation remains before per-entry metadata.
            let mut manifest = named_entries(&[("Docs/a.txt", false), ("docs/b.txt", false)]);
            manifest
                .entries
                .get_mut("Docs/a.txt")
                .unwrap()
                .origin
                .clear();
            assert_validation(
                &manifest,
                Err(("UnsafePath", "case-colliding directory paths: docs/b.txt")),
            );
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R86_VALIDATOR=legacy|candidate selection per fresh release process"]
        fn manifest_name_index_workload() {
            let selection = std::env::var("R86_VALIDATOR").expect("legacy|candidate");
            let validate: Validator = match selection.as_str() {
                "legacy" => frozen_validate_manifest,
                "candidate" => validate_manifest,
                _ => panic!("R86_VALIDATOR must be legacy or candidate"),
            };
            let count: usize = std::env::var("R86_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let case = std::env::var("R86_CASE").unwrap_or_else(|_| "flat-live".into());
            assert!(matches!(
                case.as_str(),
                "flat-live" | "mixed-tombstone" | "nested" | "single-entry"
            ));
            let path_for = |index: usize| {
                if case == "nested" {
                    format!(
                        "documents/batch-{:06}/資料/notes-{index:012}.txt",
                        index / 256
                    )
                } else if case == "single-entry" {
                    format!("documents/file-{index:012}.txt")
                } else {
                    format!("file-{index:012}.txt")
                }
            };
            let deleted = |index: usize| case == "mixed-tombstone" && index.is_multiple_of(4);
            let manifest = Manifest {
                entries: (0..count)
                    .map(|index| {
                        let path = path_for(index);
                        let entry = sample_entry(&path, index as u64 + 1, deleted(index));
                        (path, entry)
                    })
                    .collect(),
            };
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let setup = std::fs::read_to_string("/proc/self/status").unwrap();
            let setup_hwm = setup
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let mut validation_calls = 0;
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            let result = if case == "single-entry" {
                // Match applied::validate_entry's owned singleton wrapper for
                // both selectors. Wrapper clones are included in timing; this
                // workload has no allocated-byte instrumentation.
                manifest.entries.iter().try_for_each(|(path, entry)| {
                    validation_calls += 1;
                    validate(&Manifest {
                        entries: BTreeMap::from([(path.clone(), entry.clone())]),
                    })
                })
            } else {
                validation_calls = 1;
                validate(&manifest)
            };
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let rss = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();

            // Metrics precede the independent legacy result and complete input
            // oracle. Regenerate one entry at a time, avoiding an expected-map
            // clone or whole-manifest encoding during setup or measurement.
            result.unwrap();
            assert_eq!(
                validation_calls,
                if case == "single-entry" { count } else { 1 }
            );
            frozen_validate_manifest(&manifest).unwrap();
            assert_eq!(manifest.entries.len(), count);
            let mut entries = manifest.entries.iter();
            let mut hasher = Sha256::new();
            for index in 0..count {
                let path = path_for(index);
                let expected = sample_entry(&path, index as u64 + 1, deleted(index));
                let (actual_path, actual_entry) = entries.next().unwrap();
                assert_eq!(actual_path, &path);
                assert_eq!(actual_entry, &expected);
                // A deterministic length-framed entry fingerprint, not a new
                // manifest wire encoding; this is outside all measured counters.
                let encoded = serde_json::to_vec(&(actual_path, actual_entry)).unwrap();
                hasher.update((encoded.len() as u64).to_le_bytes());
                hasher.update(&encoded);
            }
            assert!(entries.next().is_none());
            let input_hash = hex::encode(hasher.finalize());
            println!(
                "validator={selection} case={case} entries={count} validation_calls={validation_calls} valid=true validation_us={} cpu_ticks={cpu} input_sha256={input_hash} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss}",
                elapsed.as_micros()
            );
        }

        // Frozen 3792692 validator; only its function name is changed.
        fn frozen_validate_manifest(manifest: &Manifest) -> Result<()> {
            recase::parent_spellings(manifest)?;
            let mut folded = BTreeSet::new();
            for (path, entry) in &manifest.entries {
                validate_path(path)?;
                // Rename history may retain several deleted spellings, but only one
                // live entry may own a portable filesystem identity.
                if !entry.deleted && !folded.insert(portable_identity(path)) {
                    return Err(Error::UnsafePath(format!("case-colliding paths: {path}")));
                }
                if entry.origin.is_empty()
                    || entry.origin.len() > 128
                    || !entry
                        .origin
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
                    || entry.modified_ms > i64::MAX as u64
                    || entry.size > i64::MAX as u64
                {
                    return Err(Error::Centeral(format!("invalid metadata for {path}")));
                }
                if entry.deleted {
                    if !entry.content_hash.is_empty()
                        || entry.size != 0
                        || entry.chunks != 0
                        || entry.object_key.is_some()
                    {
                        return Err(Error::Centeral(format!(
                            "invalid deletion metadata for {path}"
                        )));
                    }
                } else if !is_hex(&entry.content_hash, 64)
                    || entry.chunks != chunk_count(entry.size, entry_chunk_size(entry)?)?
                {
                    return Err(Error::Centeral(format!("invalid file metadata for {path}")));
                }
            }
            let live = manifest
                .entries
                .iter()
                .filter(|(_, entry)| !entry.deleted)
                .map(|(path, _)| portable_identity(path))
                .collect::<BTreeSet<_>>();
            for path in &live {
                let mut prefix = path.as_str();
                while let Some((parent, _)) = prefix.rsplit_once('/') {
                    if live.contains(parent) {
                        return Err(Error::UnsafePath(format!(
                            "file and directory collide: {path}"
                        )));
                    }
                    prefix = parent;
                }
            }
            Ok(())
        }
    }

    mod directory_scanning {
        use super::*;

        fn fixture_bytes(index: usize, size: usize) -> Vec<u8> {
            let mut bytes: Vec<_> = (0..size)
                .map(|offset| (offset as u8).wrapping_mul(17))
                .collect();
            let prefix = index.to_le_bytes();
            let count = bytes.len().min(prefix.len());
            bytes[..count].copy_from_slice(&prefix[..count]);
            bytes
        }

        fn write_fixture(root: &std::path::Path, path: &str, bytes: &[u8], seconds: u64) {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(bytes).unwrap();
            file.set_times(
                std::fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .unwrap();
        }

        fn expected_entry(bytes: &[u8], seconds: u64, origin: &str) -> ManifestEntry {
            let hash = hex::encode(Sha256::digest(bytes));
            ManifestEntry {
                object_key: Some(format!("{hash}-{FILE_CHUNK_SIZE}")),
                content_hash: hash,
                size: bytes.len() as u64,
                modified_ms: seconds * 1000,
                deleted: false,
                origin: origin.into(),
                chunks: (1 + bytes.len().saturating_sub(1) / FILE_CHUNK_SIZE) as u32,
            }
        }

        #[test]
        fn scan_owned_buffer_matches_nested_fixture_and_frozen_scanner() {
            let owned = tempfile::tempdir().unwrap();
            let root = storage::directory(owned.path(), false).unwrap();
            std::fs::create_dir_all(owned.path().join("empty/deep")).unwrap();
            assert_eq!(scan_directory(&root, "beef").unwrap(), Manifest::default());
            assert_eq!(
                legacy_scan_directory(&root, "beef").unwrap(),
                Manifest::default()
            );
            let mut expected = Manifest::default();
            for (index, (path, size)) in [
                ("a-large.bin", FILE_CHUNK_SIZE + 17),
                ("b-empty.bin", 0),
                ("nested/c-tiny.bin", 1),
                ("nested/deep/資料.bin", 2 * CHUNK_SIZE + 19),
                ("nested/deep/empty.bin", 0),
                ("z-short.bin", 7),
            ]
            .into_iter()
            .enumerate()
            {
                let bytes = fixture_bytes(index, size);
                let seconds = 1_700_000_000 + index as u64;
                write_fixture(owned.path(), path, &bytes, seconds);
                expected
                    .entries
                    .insert(path.into(), expected_entry(&bytes, seconds, "beef"));
            }
            let scanned = scan_directory(&root, "beef").unwrap();
            assert_eq!(scanned, expected);
            assert_eq!(scanned, legacy_scan_directory(&root, "beef").unwrap());
            // A later traversal must see fresh bytes and origin, with no digest
            // state or trailing bytes retained from the formerly large file.
            write_fixture(owned.path(), "a-large.bin", b"short now", 1_700_000_100);
            expected.entries.insert(
                "a-large.bin".into(),
                expected_entry(b"short now", 1_700_000_100, "cafe"),
            );
            for value in expected.entries.values_mut() {
                value.origin = "cafe".into();
            }
            assert_eq!(scan_directory(&root, "cafe").unwrap(), expected);
            assert_eq!(legacy_scan_directory(&root, "cafe").unwrap(), expected);
        }

        #[test]
        fn reused_digest_buffer_preserves_short_reads_eof_errors_and_reuse() {
            struct Reader<'a> {
                remaining: &'a [u8],
                width: usize,
                fail: bool,
                requests: Vec<(usize, usize)>,
            }
            impl Read for Reader<'_> {
                fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                    self.requests.push((buffer.as_ptr() as usize, buffer.len()));
                    if self.remaining.is_empty() && self.fail {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "ordinary read interruption",
                        ));
                    }
                    let count = self.remaining.len().min(self.width).min(buffer.len());
                    buffer[..count].copy_from_slice(&self.remaining[..count]);
                    self.remaining = &self.remaining[count..];
                    Ok(count)
                }
            }
            let mut buffer = vec![0xa5; CHUNK_SIZE];
            let address = buffer.as_ptr() as usize;
            for (index, (size, width)) in [
                (2 * CHUNK_SIZE + 17, 997),
                (0, 11),
                (7, 2),
                (CHUNK_SIZE + 3, CHUNK_SIZE),
            ]
            .into_iter()
            .enumerate()
            {
                let bytes = fixture_bytes(index, size);
                let mut actual = Reader {
                    remaining: &bytes,
                    width,
                    fail: false,
                    requests: Vec::new(),
                };
                let mut legacy = Reader {
                    remaining: &bytes,
                    width,
                    fail: false,
                    requests: Vec::new(),
                };
                let result = digest_reader_with_buffer(&mut actual, &mut buffer).unwrap();
                assert_eq!(result, (hex::encode(Sha256::digest(&bytes)), size as u64));
                assert_eq!(result, legacy_digest_reader(&mut legacy).unwrap());
                assert_eq!(result, digest_reader(&mut bytes.as_slice()).unwrap());
                assert!(actual.remaining.is_empty());
                assert_eq!(actual.requests.len(), legacy.requests.len());
                assert!(
                    actual
                        .requests
                        .iter()
                        .all(|request| *request == (address, CHUNK_SIZE))
                );
                assert!(legacy.requests.iter().all(|(_, size)| *size == CHUNK_SIZE));
            }
            let bytes = fixture_bytes(9, CHUNK_SIZE + 19);
            let mut failed = Reader {
                remaining: &bytes,
                width: 997,
                fail: true,
                requests: Vec::new(),
            };
            let mut legacy = Reader {
                remaining: &bytes,
                width: 997,
                fail: true,
                requests: Vec::new(),
            };
            let Error::Io(error) = digest_reader_with_buffer(&mut failed, &mut buffer).unwrap_err()
            else {
                panic!("read error must retain its I/O classification");
            };
            let Error::Io(expected) = legacy_digest_reader(&mut legacy).unwrap_err() else {
                panic!("legacy I/O error");
            };
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            assert_eq!(error.kind(), expected.kind());
            assert_eq!(error.to_string(), expected.to_string());
            assert!(failed.requests.len() > 1);
            assert_eq!(
                failed.requests.len(),
                legacy.requests.len(),
                "no retry after an error"
            );
            assert!(
                failed
                    .requests
                    .iter()
                    .all(|request| *request == (address, CHUNK_SIZE))
            );
            let Error::ScanIo {
                operation,
                path,
                source,
            } = scan_error("read file", "nested/file.bin", error)
            else {
                panic!("scan context must retain the original read error");
            };
            assert_eq!((operation, path.as_str()), ("read file", "nested/file.bin"));
            assert_eq!(source.kind(), expected.kind());
            assert_eq!(source.to_string(), expected.to_string());

            // A zero read remains EOF even with unread input. Reusing the same
            // buffer after either EOF or an error must start a fresh digest.
            let mut zero = Reader {
                remaining: &bytes,
                width: 0,
                fail: false,
                requests: Vec::new(),
            };
            assert_eq!(
                digest_reader_with_buffer(&mut zero, &mut buffer).unwrap(),
                (hex::encode(Sha256::digest(b"")), 0)
            );
            assert_eq!(zero.requests, [(address, CHUNK_SIZE)]);
            assert_eq!(zero.remaining, bytes);
            assert_eq!(
                digest_reader_with_buffer(&mut b"ok".as_slice(), &mut buffer).unwrap(),
                (hex::encode(Sha256::digest(b"ok")), 2)
            );
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R84_SCANNER=legacy|candidate selection per fresh release process"]
        fn directory_scan_buffer_workload() {
            type Scanner = fn(&Dir, &str) -> Result<Manifest>;
            let selection = std::env::var("R84_SCANNER").expect("legacy|candidate");
            let scan: Scanner = match selection.as_str() {
                "legacy" => legacy_scan_directory,
                "candidate" => scan_directory,
                _ => panic!("R84_SCANNER must be legacy or candidate"),
            };
            let count: usize = std::env::var("R84_FILES")
                .unwrap_or_else(|_| "8000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let case = std::env::var("R84_CASE").unwrap_or_else(|_| "small".into());
            assert!(matches!(case.as_str(), "small" | "mixed"));
            let path_for = |index| {
                format!(
                    "batch-{:04}/nested/group-{:02}/file-{index:08}.bin",
                    index / 512,
                    index / 64 % 8
                )
            };
            let size_for = |index: usize| {
                if case == "mixed" && index.is_multiple_of(64) {
                    2 * CHUNK_SIZE + 17
                } else {
                    [0, 1024, 4096][index % 3]
                }
            };
            let owned = tempfile::tempdir().unwrap();
            let root = storage::directory(owned.path(), false).unwrap();
            let mut fixture_bytes_total = 0u64;
            for index in 0..count {
                let bytes = fixture_bytes(index, size_for(index));
                fixture_bytes_total += bytes.len() as u64;
                write_fixture(
                    owned.path(),
                    &path_for(index),
                    &bytes,
                    1_700_000_000 + index as u64,
                );
            }
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let io_counts = || {
                let status = std::fs::read_to_string("/proc/self/io").unwrap();
                let field = |name: &str| {
                    status
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix(name)
                                .map(|value| value.trim().parse::<u64>().unwrap())
                        })
                        .unwrap()
                };
                (field("rchar:"), field("syscr:"), field("read_bytes:"))
            };
            let setup = std::fs::read_to_string("/proc/self/status").unwrap();
            let setup_hwm = setup
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let before_io = io_counts();
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            let manifest = scan(&root, "beef").unwrap();
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let after_io = io_counts();
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let rss = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();

            // Capture all counters before any output oracle or second scan.
            // Only one payload is generated at a time, both in setup and here.
            assert_eq!(manifest.entries.len(), count);
            for index in 0..count {
                let bytes = fixture_bytes(index, size_for(index));
                assert_eq!(
                    manifest.entries[&path_for(index)],
                    expected_entry(&bytes, 1_700_000_000 + index as u64, "beef")
                );
            }
            assert_eq!(manifest, legacy_scan_directory(&root, "beef").unwrap());
            let output_hash = digest(&serde_json::to_vec(&manifest).unwrap());
            println!(
                "scanner={selection} case={case} files={count} fixture_bytes={fixture_bytes_total} scan_us={} cpu_ticks={cpu} process_rchar={} process_syscr={} process_read_bytes={} output_sha256={output_hash} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss}",
                elapsed.as_micros(),
                after_io.0 - before_io.0,
                after_io.1 - before_io.1,
                after_io.2 - before_io.2
            );
        }

        // Frozen d775efa scanner and digest implementation. Only function names
        // and their internal calls are changed for the independent selector.
        fn legacy_scan_directory(root: &Dir, origin: &str) -> Result<Manifest> {
            let mut manifest = Manifest::default();
            legacy_scan_children(root, "", origin, &mut manifest)?;
            Ok(manifest)
        }

        fn legacy_scan_children(
            dir: &Dir,
            prefix: &str,
            origin: &str,
            manifest: &mut Manifest,
        ) -> Result<()> {
            use cap_fs_ext::DirExt;
            let entries = dir
                .entries()
                .map_err(|error| scan_error("read folder", prefix, error))?;
            for item in entries {
                // An iterator failure has no known child name, so identify its parent.
                let item = item.map_err(|error| scan_error("read folder", prefix, error))?;
                let raw_name = item.file_name();
                let name = raw_name
                    .to_str()
                    .ok_or_else(|| Error::UnsafePath("non-UTF-8 filename".into()))?;
                if reserved_name(name) {
                    continue;
                }
                let path = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                validate_path(&path)?;
                let kind = item
                    .file_type()
                    .map_err(|error| scan_error("inspect entry", &path, error))?;
                if kind.is_symlink() {
                    return Err(Error::UnsafePath(path));
                }
                if kind.is_dir() {
                    let child = dir
                        .open_dir_nofollow(name)
                        .map_err(|error| scan_error("open folder", &path, error))?;
                    legacy_scan_children(&child, &path, origin, manifest)?;
                    continue;
                }
                if !kind.is_file() {
                    return Err(Error::UnsafePath(path));
                }
                let mut file = storage::read_name(dir, name)
                    .map_err(|error| scan_error("read file", &path, error))?;
                let metadata = file
                    .metadata()
                    .map_err(|error| scan_error("read file information", &path, error))?;
                let (hash, size) = legacy_digest_reader(&mut file)
                    .map_err(|error| scan_error("read file", &path, error))?;
                let modified_ms = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok())
                    .map(|duration| {
                        duration
                            .as_millis()
                            .try_into()
                            .unwrap_or(i64::MAX as u64)
                            .min(i64::MAX as u64)
                    })
                    .unwrap_or_default();
                manifest.entries.insert(
                    path,
                    ManifestEntry {
                        object_key: Some(format!("{hash}-{FILE_CHUNK_SIZE}")),
                        content_hash: hash,
                        size,
                        modified_ms,
                        deleted: false,
                        origin: origin.into(),
                        chunks: chunk_count(size, FILE_CHUNK_SIZE as u64)?,
                    },
                );
            }
            Ok(())
        }

        fn legacy_digest_reader(reader: &mut impl Read) -> Result<(String, u64)> {
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buffer = vec![0; CHUNK_SIZE];
            loop {
                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
                size = size
                    .checked_add(count as u64)
                    .ok_or_else(|| Error::Centeral("file is too large".into()))?;
            }
            Ok((hex::encode(hasher.finalize()), size))
        }
    }

    mod spelling_projection {
        use super::*;
        use std::cell::RefCell;

        type Probe = (char, String, String);

        fn reconcile(
            legacy: bool,
            scanned: &mut Manifest,
            baseline: &Manifest,
            same_file: impl FnMut(&str, &str) -> Result<bool>,
            same_directory: impl FnMut(&str, &str) -> Result<bool>,
        ) -> Result<()> {
            if legacy {
                frozen_reconcile(scanned, baseline, same_file, same_directory)
            } else {
                reconcile_baseline_spellings_with(scanned, baseline, same_file, same_directory)
            }
        }

        fn fixture(count: usize, change: &str) -> (Manifest, Manifest) {
            assert!(count > 0);
            let changed = match change {
                "stable" => None,
                "early" => Some(0),
                "late" => Some(count - 1),
                _ => panic!("change must be stable, early or late"),
            };
            let mut scanned = Manifest::default();
            let mut baseline = Manifest::default();
            for index in 0..count {
                let (raw, saved) = if changed == Some(index) {
                    (
                        format!("documents/item-{index:012}-cafe\u{301}.txt"),
                        format!("documents/item-{index:012}-café.txt"),
                    )
                } else {
                    let path = format!("documents/item-{index:012}.txt");
                    (path.clone(), path)
                };
                let entry = valid_entry(raw.as_bytes(), index as u64 + 1, "beef");
                scanned.entries.insert(raw, entry.clone());
                baseline.entries.insert(saved, entry);
            }
            (scanned, baseline)
        }

        fn expected_probes(count: usize, change: &str) -> Vec<Probe> {
            let index = match change {
                "stable" => return Vec::new(),
                "early" => 0,
                "late" => count - 1,
                _ => unreachable!(),
            };
            vec![(
                'f',
                format!("documents/item-{index:012}-cafe\u{301}.txt"),
                format!("documents/item-{index:012}-café.txt"),
            )]
        }

        #[test]
        fn cached_complete_parents_match_full_walk_and_failure_atomicity() {
            // The existing frozen_reconcile below always walks every ancestor.
            // Explicit outputs/traces keep an accidental fixture error from
            // making both implementations agree without exercising the cache.
            let paths = [
                ("Ambig/Cafe\u{301}/a", "Ambig/Cafe\u{301}/a"),
                ("Ambig/Cafe\u{301}/b", "Ambig/Cafe\u{301}/b"),
                (
                    "Ambig/Cafe\u{301}/e\u{301}.txt",
                    "Ambig/Cafe\u{301}/e\u{301}.txt",
                ),
                (
                    "Ambig/Cafe\u{301}/nested/e\u{301}.txt",
                    "Ambig/Cafe\u{301}/nested/e\u{301}.txt",
                ),
                ("Ambig/Cafe\u{301}/nested/z", "Ambig/Cafe\u{301}/nested/z"),
                ("Cafe\u{301}/Dept/a", "Café/Dept/a"),
                ("Cafe\u{301}/Dept/b", "Café/Dept/b"),
                ("Cafe\u{301}/Dept/e\u{301}.txt", "Café/Dept/é.txt"),
                ("Cafe\u{301}/Dept/nested/c", "Café/Dept/nested/c"),
                ("Cafe\u{301}/Dept/nested/d", "Café/Dept/nested/d"),
                ("Missing/De\u{301}pt/a", "Missing/De\u{301}pt/a"),
                ("Missing/De\u{301}pt/b", "Missing/De\u{301}pt/b"),
                (
                    "Missing/De\u{301}pt/e\u{301}.txt",
                    "Missing/De\u{301}pt/e\u{301}.txt",
                ),
                (
                    "Missing/De\u{301}pt/nested/e\u{301}.txt",
                    "Missing/De\u{301}pt/nested/e\u{301}.txt",
                ),
                (
                    "Missing/De\u{301}pt/nested/z",
                    "Missing/De\u{301}pt/nested/z",
                ),
                ("Stable/A/B/a", "Stable/A/B/a"),
                ("Stable/A/B/b", "Stable/A/B/b"),
                ("Stable/A/B/c", "Stable/A/B/c"),
                ("flat", "flat"),
            ];
            let mut original = Manifest::default();
            let mut expected = Manifest::default();
            for (index, (raw, wanted)) in paths.into_iter().enumerate() {
                let entry = valid_entry(raw.as_bytes(), index as u64 + 20, "b");
                original.entries.insert(raw.into(), entry.clone());
                expected.entries.insert(wanted.into(), entry);
            }
            validate_manifest(&original).unwrap();
            validate_manifest(&expected).unwrap();
            let baseline = Manifest {
                entries: [
                    // Recovery overlays can retain ambiguous parent spellings.
                    "Ambig/Cafe\u{301}/a",
                    "Ambig/Café/b",
                    "Ambig/Café/é.txt",
                    "Ambig/Café/nested/é.txt",
                    "Café/Dept/a",
                    "Café/Dept/é.txt",
                    "Missing/Dépt/a",
                    "Missing/Dépt/é.txt",
                    "Missing/Dépt/nested/é.txt",
                ]
                .into_iter()
                .map(|path| (path.into(), valid_entry(b"saved", 1, "a")))
                .collect(),
            };
            let expected_probes: Vec<Probe> = [
                ('d', "Cafe\u{301}", "Café"),
                ('d', "Cafe\u{301}/Dept", "Café/Dept"),
                ('f', "Cafe\u{301}/Dept/e\u{301}.txt", "Café/Dept/é.txt"),
                ('d', "Cafe\u{301}/Dept/nested", "Café/Dept/nested"),
                ('d', "Missing/De\u{301}pt", "Missing/Dépt"),
            ]
            .into_iter()
            .map(|(kind, raw, wanted)| (kind, raw.into(), wanted.into()))
            .collect();

            for reject_nested in [false, true] {
                let probe_count = if reject_nested { 4 } else { 5 };
                // Fail each callback, including a file below a repeated full
                // parent and new descendants after earlier successful changes.
                for fail_at in 0..=probe_count {
                    let run = |legacy| {
                        let mut actual = original.clone();
                        let probes = RefCell::new(Vec::<Probe>::new());
                        let probe = |kind, raw: &str, wanted: &str| {
                            let mut probes = probes.borrow_mut();
                            probes.push((kind, raw.into(), wanted.into()));
                            if probes.len() == fail_at {
                                return Err(Error::Io(std::io::Error::new(
                                    std::io::ErrorKind::Interrupted,
                                    "modeled cached-parent callback failure",
                                )));
                            }
                            Ok(!(kind == 'd'
                                && (raw == "Missing/De\u{301}pt"
                                    || (reject_nested && raw == "Cafe\u{301}/Dept/nested"))))
                        };
                        let result = reconcile(
                            legacy,
                            &mut actual,
                            &baseline,
                            |raw, wanted| probe('f', raw, wanted),
                            |raw, wanted| probe('d', raw, wanted),
                        )
                        .map_err(|error| match error {
                            Error::Io(error) => ("io", Some(error.kind()), error.to_string()),
                            Error::Centeral(message) => ("centeral", None, message),
                            Error::UnsafePath(message) => ("path", None, message),
                            other => panic!("unexpected reconciliation error: {other}"),
                        });
                        (result, actual, probes.into_inner())
                    };
                    let reference = run(true);
                    let candidate = run(false);
                    assert_eq!(candidate, reference);
                    let (result, actual, probes) = candidate;
                    let expected_error = if fail_at != 0 {
                        Some((
                            "io",
                            Some(std::io::ErrorKind::Interrupted),
                            "modeled cached-parent callback failure".to_owned(),
                        ))
                    } else if reject_nested {
                        Some((
                            "centeral",
                            None,
                            "local directory changed while reconciling its parent; retry synchronization".to_owned(),
                        ))
                    } else {
                        None
                    };
                    assert_eq!(result.as_ref().err(), expected_error.as_ref());
                    assert_eq!(&actual, if result.is_ok() { &expected } else { &original });
                    assert_eq!(
                        probes,
                        expected_probes[..if fail_at == 0 { probe_count } else { fail_at }]
                    );
                }
            }

            // A fully unchanged call must also retain the original entry map.
            let stable = Manifest {
                entries: original
                    .entries
                    .iter()
                    .filter(|(path, _)| path.starts_with("Stable/") || path.as_str() == "flat")
                    .map(|(path, entry)| (path.clone(), entry.clone()))
                    .collect(),
            };
            for legacy in [true, false] {
                let mut actual = stable.clone();
                let address = actual.entries.values().next().map(std::ptr::from_ref);
                reconcile(
                    legacy,
                    &mut actual,
                    &stable,
                    |_, _| panic!("unchanged files need no probe"),
                    |_, _| panic!("unchanged parents need no probe"),
                )
                .unwrap();
                assert_eq!(actual, stable);
                if !legacy {
                    assert_eq!(
                        actual.entries.values().next().map(std::ptr::from_ref),
                        address
                    );
                }
            }
        }

        #[test]
        fn unchanged_and_declined_aliases_keep_entries_and_probe_order() {
            for (raw, saved, expected) in [
                ("", "", Vec::<Probe>::new()),
                ("Docs/note.txt", "Docs/note.txt", Vec::<Probe>::new()),
                (
                    "Docs/cafe\u{301}.txt",
                    "Docs/café.txt",
                    vec![('f', "Docs/cafe\u{301}.txt".into(), "Docs/café.txt".into())],
                ),
                (
                    "Cafe\u{301}/note.txt",
                    "Café/note.txt",
                    vec![('d', "Cafe\u{301}".into(), "Café".into())],
                ),
            ] {
                for legacy in [true, false] {
                    let mut scanned = Manifest::default();
                    let mut baseline = Manifest::default();
                    if !raw.is_empty() {
                        scanned
                            .entries
                            .insert(raw.into(), valid_entry(b"local", 20, "b"));
                        baseline
                            .entries
                            .insert(saved.into(), valid_entry(b"saved", 10, "a"));
                    }
                    let original = scanned.clone();
                    let address = scanned.entries.values().next().map(std::ptr::from_ref);
                    let probes = RefCell::new(Vec::<Probe>::new());
                    reconcile(
                        legacy,
                        &mut scanned,
                        &baseline,
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('f', actual.into(), requested.into()));
                            Ok(false)
                        },
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('d', actual.into(), requested.into()));
                            Ok(false)
                        },
                    )
                    .unwrap();
                    assert_eq!(scanned, original);
                    assert_eq!(probes.into_inner(), expected);
                    if !legacy {
                        assert_eq!(
                            scanned.entries.values().next().map(std::ptr::from_ref),
                            address,
                            "an unchanged result keeps the original entry allocation"
                        );
                    }
                }
            }
        }

        #[test]
        fn early_and_late_projection_keep_metadata_and_frozen_probe_trace() {
            for change in ["early", "late"] {
                for legacy in [true, false] {
                    let (mut scanned, baseline) = fixture(5, change);
                    let original = scanned.clone();
                    let probes = RefCell::new(Vec::<Probe>::new());
                    reconcile(
                        legacy,
                        &mut scanned,
                        &baseline,
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('f', actual.into(), requested.into()));
                            Ok(true)
                        },
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('d', actual.into(), requested.into()));
                            Ok(true)
                        },
                    )
                    .unwrap();
                    assert_ne!(original, baseline);
                    assert_eq!(scanned, baseline);
                    assert_eq!(probes.into_inner(), expected_probes(5, change));
                    validate_manifest(&scanned).unwrap();
                }
            }
        }

        #[test]
        fn later_probe_errors_and_projection_collision_keep_original_map() {
            for directory_failure in [false, true] {
                for legacy in [true, false] {
                    let (last_raw, last_saved) = if directory_failure {
                        ("z/Cafe\u{301}/note.txt", "z/Café/note.txt")
                    } else {
                        ("z/e\u{301}.txt", "z/é.txt")
                    };
                    let mut scanned = Manifest {
                        entries: BTreeMap::from([
                            ("a/e\u{301}.txt".into(), valid_entry(b"first", 20, "b")),
                            (last_raw.into(), valid_entry(b"last", 30, "b")),
                        ]),
                    };
                    let baseline = Manifest {
                        entries: BTreeMap::from([
                            ("a/é.txt".into(), valid_entry(b"old first", 10, "a")),
                            (last_saved.into(), valid_entry(b"old last", 10, "a")),
                        ]),
                    };
                    let original = scanned.clone();
                    let probes = RefCell::new(Vec::<Probe>::new());
                    let failure = || {
                        Error::Io(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "modeled later identity failure",
                        ))
                    };
                    let result = reconcile(
                        legacy,
                        &mut scanned,
                        &baseline,
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('f', actual.into(), requested.into()));
                            if actual.starts_with("z/") {
                                Err(failure())
                            } else {
                                Ok(true)
                            }
                        },
                        |actual, requested| {
                            probes
                                .borrow_mut()
                                .push(('d', actual.into(), requested.into()));
                            Err(failure())
                        },
                    );
                    let Err(Error::Io(error)) = result else {
                        panic!("expected the original identity I/O error");
                    };
                    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
                    assert_eq!(error.to_string(), "modeled later identity failure");
                    assert_eq!(scanned, original);
                    let last_probe: Probe = if directory_failure {
                        ('d', "z/Cafe\u{301}".into(), "z/Café".into())
                    } else {
                        ('f', last_raw.into(), last_saved.into())
                    };
                    assert_eq!(
                        probes.into_inner(),
                        vec![('f', "a/e\u{301}.txt".into(), "a/é.txt".into()), last_probe]
                    );
                }
            }

            // A valid historical tombstone can share a normalized identity with
            // a live row. Projecting it must still detect an exact-key collision.
            for legacy in [true, false] {
                let mut deleted = valid_entry(b"removed", 10, "a");
                deleted.content_hash.clear();
                deleted.size = 0;
                deleted.deleted = true;
                deleted.chunks = 0;
                deleted.object_key = None;
                let mut scanned = Manifest {
                    entries: BTreeMap::from([
                        ("a/e\u{301}.txt".into(), valid_entry(b"first", 20, "b")),
                        ("z/e\u{301}.txt".into(), deleted),
                        ("z/é.txt".into(), valid_entry(b"live", 30, "b")),
                    ]),
                };
                validate_manifest(&scanned).unwrap();
                let baseline = Manifest {
                    entries: BTreeMap::from([
                        ("a/é.txt".into(), valid_entry(b"old first", 10, "a")),
                        ("z/é.txt".into(), valid_entry(b"old last", 10, "a")),
                    ]),
                };
                let original = scanned.clone();
                let probes = RefCell::new(Vec::<Probe>::new());
                let result = reconcile(
                    legacy,
                    &mut scanned,
                    &baseline,
                    |actual, requested| {
                        probes
                            .borrow_mut()
                            .push(('f', actual.into(), requested.into()));
                        Ok(true)
                    },
                    |_, _| panic!("exact parent spellings need no directory probe"),
                );
                assert!(matches!(result, Err(Error::UnsafePath(message))
                    if message == "ambiguous normalized baseline spelling: z/é.txt"));
                assert_eq!(scanned, original);
                assert_eq!(
                    probes.into_inner(),
                    vec![
                        ('f', "a/e\u{301}.txt".to_owned(), "a/é.txt".to_owned()),
                        ('f', "z/e\u{301}.txt".to_owned(), "z/é.txt".to_owned()),
                    ]
                );
            }
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R85_PROJECTOR=legacy|candidate selection per fresh release process"]
        fn spelling_projection_workload() {
            let selection = std::env::var("R85_PROJECTOR").expect("legacy|candidate");
            let legacy = match selection.as_str() {
                "legacy" => true,
                "candidate" => false,
                _ => panic!("R85_PROJECTOR must be legacy or candidate"),
            };
            let count: usize = std::env::var("R85_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            let change = std::env::var("R85_CHANGE").unwrap_or_else(|_| "stable".into());
            let (mut scanned, baseline) = fixture(count, &change);
            let probes = RefCell::new(Vec::<Probe>::new());
            // No reconciliation, full expected clone or encoded output in setup.
            // These callbacks model identity answers; no filesystem is consulted.
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let setup_status = std::fs::read_to_string("/proc/self/status").unwrap();
            let setup_hwm = setup_status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            reconcile(
                legacy,
                &mut scanned,
                &baseline,
                |actual, requested| {
                    probes
                        .borrow_mut()
                        .push(('f', actual.into(), requested.into()));
                    Ok(true)
                },
                |actual, requested| {
                    probes
                        .borrow_mut()
                        .push(('d', actual.into(), requested.into()));
                    Ok(true)
                },
            )
            .unwrap();
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let rss = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();

            // Full semantic, metadata and callback-order oracles follow metrics.
            assert_eq!(scanned, baseline);
            validate_manifest(&scanned).unwrap();
            let probes = probes.into_inner();
            assert_eq!(probes, expected_probes(count, &change));
            let output_hash = digest(&serde_json::to_vec(&scanned).unwrap());
            println!(
                "projector={selection} change={change} entries={count} projection_us={} cpu_ticks={cpu} callbacks={} output_sha256={output_hash} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss}",
                elapsed.as_micros(),
                probes.len(),
            );
        }

        // Frozen d775efa implementation; only the function name is changed.
        fn frozen_reconcile(
            scanned: &mut Manifest,
            baseline: &Manifest,
            mut same_file: impl FnMut(&str, &str) -> Result<bool>,
            mut same_directory: impl FnMut(&str, &str) -> Result<bool>,
        ) -> Result<()> {
            fn index_spelling<'a>(index: &mut BTreeMap<String, Option<&'a str>>, path: &'a str) {
                index
                    .entry(path.nfc().collect::<String>())
                    .and_modify(|candidate| {
                        if candidate.is_some_and(|existing| existing != path) {
                            *candidate = None;
                        }
                    })
                    .or_insert(Some(path));
            }
            fn joined(parent: &str, name: &str) -> String {
                if parent.is_empty() {
                    name.to_owned()
                } else {
                    format!("{parent}/{name}")
                }
            }

            // The actual scan must be unambiguous. A recovery overlay may temporarily
            // contain old and newly committed live aliases before observe restores a
            // recorded deletion, so it is not validated as a final merged manifest.
            validate_manifest(scanned)?;
            let mut live = BTreeMap::new();
            let mut directories = BTreeMap::new();
            for (path, entry) in &baseline.entries {
                if !entry.deleted {
                    index_spelling(&mut live, path);
                    let mut prefix = path.as_str();
                    while let Some((parent, _)) = prefix.rsplit_once('/') {
                        index_spelling(&mut directories, parent);
                        prefix = parent;
                    }
                }
            }
            // Each raw directory gets one chosen spelling, reused by every descendant.
            // The flag blocks deeper overrides after an ambiguous or missing alias.
            let mut parents: BTreeMap<String, (String, bool)> = BTreeMap::new();
            let mut projected = BTreeMap::new();
            for (path, entry) in &scanned.entries {
                let (raw_parent, raw_name) = path.rsplit_once('/').unwrap_or(("", path));
                let mut prefix = String::new();
                let mut chosen_parent = String::new();
                let mut blocked = false;
                for component in raw_parent.split('/').filter(|part| !part.is_empty()) {
                    prefix = joined(&prefix, component);
                    if let Some((chosen, inherited)) = parents.get(&prefix) {
                        chosen_parent = chosen.clone();
                        blocked = *inherited;
                        continue;
                    }
                    let fallback = joined(&chosen_parent, component);
                    let candidate = directories.get(&prefix.nfc().collect::<String>());
                    blocked |= matches!(candidate, Some(None));
                    let mut requested = fallback.clone();
                    if !blocked && let Some(Some(candidate)) = candidate {
                        requested = joined(
                            &chosen_parent,
                            candidate
                                .rsplit_once('/')
                                .map_or(*candidate, |(_, name)| name),
                        );
                    }
                    if requested != prefix && !same_directory(&prefix, &requested)? {
                        // A missing requested name is a real rename on a filesystem
                        // where normalization spellings are distinct. Preserve it.
                        blocked = true;
                        if requested == fallback {
                            return Err(Error::Centeral(
                                "local directory changed while reconciling its parent; retry synchronization"
                                    .into(),
                            ));
                        }
                        requested = fallback;
                        if requested != prefix && !same_directory(&prefix, &requested)? {
                            return Err(Error::Centeral(
                                "local directory changed while reconciling its parent; retry synchronization"
                                    .into(),
                            ));
                        }
                    }
                    parents.insert(prefix.clone(), (requested.clone(), blocked));
                    chosen_parent = requested;
                }

                let mut chosen_name = raw_name;
                if !blocked
                    && !baseline
                        .entries
                        .get(path)
                        .is_some_and(|entry| !entry.deleted)
                    && let Some(Some(candidate)) = live.get(&path.nfc().collect::<String>())
                {
                    chosen_name = candidate
                        .rsplit_once('/')
                        .map_or(*candidate, |(_, name)| name);
                }
                let mut requested = joined(&chosen_parent, chosen_name);
                if chosen_name != raw_name && !same_file(path, &requested)? {
                    requested = joined(&chosen_parent, raw_name);
                }
                if projected.insert(requested.clone(), entry.clone()).is_some() {
                    return Err(Error::UnsafePath(format!(
                        "ambiguous normalized baseline spelling: {requested}"
                    )));
                }
            }
            let projected = Manifest { entries: projected };
            validate_manifest(&projected)?;
            // Commit only after the entire parent plan and all identities agree.
            // Content metadata, baseline tombstones and journal state remain intact.
            *scanned = projected;
            Ok(())
        }
    }

    mod manifest_persistence {
        use super::*;

        const ID: &str = "0123456789abcdef0123456789abcdef";

        // Frozen pre-R82 implementation; only the method receiver is renamed.
        fn legacy_save(engine: &SyncEngine, id: &str, manifest: &Manifest) -> Result<()> {
            validate_id(id)?;
            validate_manifest(manifest)?;
            storage::atomic_write(
                &engine.state_dir()?,
                &format!("{id}.json"),
                &serde_json::to_vec_pretty(manifest)?,
            )
        }

        fn representative_manifest(count: usize) -> Manifest {
            Manifest {
                entries: (0..count)
                    .map(|index| {
                        let path = format!("documents/item-{index:012}.txt");
                        let mut value = valid_entry(path.as_bytes(), index as u64 + 1, "beef");
                        if index.is_multiple_of(17) {
                            value.content_hash.clear();
                            value.size = 0;
                            value.deleted = true;
                            value.chunks = 0;
                            value.object_key = None;
                        } else if index.is_multiple_of(11) {
                            value.object_key = None;
                        }
                        (path, value)
                    })
                    .collect(),
            }
        }

        #[test]
        fn streamed_manifest_matches_legacy_pretty_bytes_and_round_trips() {
            let owned = tempfile::tempdir().unwrap();
            let engine = SyncEngine::open(owned.path().canonicalize().unwrap()).unwrap();
            let state = engine.state_dir().unwrap();
            let name = format!("{ID}.json");
            let mut legacy = valid_entry(b"legacy", 20, "ab-cd");
            legacy.object_key = None;
            let mut deleted = valid_entry(b"deleted", i64::MAX as u64, "beef");
            deleted.content_hash.clear();
            deleted.size = 0;
            deleted.deleted = true;
            deleted.chunks = 0;
            deleted.object_key = None;
            let mixed = Manifest {
                entries: BTreeMap::from([
                    (
                        "資料/é.txt".into(),
                        valid_entry("本文".as_bytes(), 30, "cafe"),
                    ),
                    ("z-empty.txt".into(), valid_entry(b"", 10, "a")),
                    ("a-legacy.txt".into(), legacy),
                    ("removed.txt".into(), deleted),
                ]),
            };
            for manifest in [Manifest::default(), mixed] {
                legacy_save(&engine, ID, &manifest).unwrap();
                let expected = state.read(&name).unwrap();
                if manifest.entries.is_empty() {
                    assert_eq!(expected, b"{\n  \"entries\": {}\n}");
                } else {
                    let json: serde_json::Value = serde_json::from_slice(&expected).unwrap();
                    assert!(json["entries"]["a-legacy.txt"].get("object_key").is_none());
                    assert!(json["entries"]["removed.txt"].get("object_key").is_none());
                    assert!(json["entries"]["資料/é.txt"]["object_key"].is_string());
                }
                let writes = storage::durability_writes::Recorder::start();
                engine.save_manifest(ID, &manifest).unwrap();
                assert_eq!(writes.bytes(), expected.len() as u64);
                drop(writes);
                let actual = state.read(&name).unwrap();
                assert_eq!(actual, expected);
                assert_eq!(
                    serde_json::from_slice::<Manifest>(&actual).unwrap(),
                    manifest
                );
                assert_eq!(engine.load_manifest(ID).unwrap(), manifest);
                assert_eq!(state.entries().unwrap().count(), 1, "no temporary remains");
            }
        }

        #[test]
        fn rejected_manifest_keeps_validation_order_and_existing_target() {
            let owned = tempfile::tempdir().unwrap();
            let engine = SyncEngine::open(owned.path().canonicalize().unwrap()).unwrap();
            let state = engine.state_dir().unwrap();
            let name = format!("{ID}.json");
            let valid = representative_manifest(2);
            legacy_save(&engine, ID, &valid).unwrap();
            let old = state.read(&name).unwrap();
            let mut bad = Manifest {
                entries: BTreeMap::from([
                    ("a.txt".into(), valid_entry(b"a", 10, "a")),
                    ("z.txt".into(), valid_entry(b"z", 20, "b")),
                ]),
            };
            bad.entries.get_mut("a.txt").unwrap().origin.clear();
            bad.entries.get_mut("z.txt").unwrap().deleted = true;
            for id in ["short", ID] {
                let expected = legacy_save(&engine, id, &bad).unwrap_err();
                let writes = storage::durability_writes::Recorder::start();
                let actual = engine.save_manifest(id, &bad).unwrap_err();
                assert_eq!(writes.bytes(), 0);
                drop(writes);
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                if id == ID {
                    assert!(
                        matches!(actual, Error::Centeral(message) if message == "invalid metadata for a.txt")
                    );
                }
                assert_eq!(state.read(&name).unwrap(), old);
                assert_eq!(state.entries().unwrap().count(), 1);
            }
            bad.entries.get_mut("a.txt").unwrap().origin = "a".into();
            assert!(
                matches!(engine.save_manifest(ID, &bad), Err(Error::Centeral(message))
                if message == "invalid deletion metadata for z.txt")
            );
            assert_eq!(state.read(&name).unwrap(), old);
            assert_eq!(state.entries().unwrap().count(), 1);
        }

        #[test]
        fn streamed_manifest_preserves_original_io_cause_and_non_io_state_error() {
            #[derive(Debug)]
            struct Cause(u32);
            impl std::fmt::Display for Cause {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    write!(f, "manifest writer failure {}", self.0)
                }
            }
            impl std::error::Error for Cause {}
            struct FailingWriter {
                os_error: bool,
            }
            impl Write for FailingWriter {
                fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                    Err(if self.os_error {
                        std::io::Error::from_raw_os_error(28)
                    } else {
                        std::io::Error::new(std::io::ErrorKind::BrokenPipe, Cause(17))
                    })
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            for os_error in [false, true] {
                let result = SyncEngine::write_manifest(
                    &mut FailingWriter { os_error },
                    &Manifest::default(),
                );
                let Err(Error::Io(error)) = result else {
                    panic!("expected original I/O failure")
                };
                if os_error {
                    assert_eq!(error.raw_os_error(), Some(28));
                    assert_eq!(error.kind(), std::io::Error::from_raw_os_error(28).kind());
                } else {
                    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
                    assert_eq!(
                        error.get_ref().unwrap().downcast_ref::<Cause>().unwrap().0,
                        17
                    );
                    assert_eq!(error.to_string(), "manifest writer failure 17");
                }
            }
            let json_error =
                <serde_json::Error as serde::ser::Error>::custom("serialization rejected");
            assert!(
                matches!(SyncEngine::manifest_write_error(json_error), Error::State(error)
                if !error.is_io() && error.to_string() == "serialization rejected")
            );
        }

        #[test]
        fn streamed_manifest_failed_flush_keeps_old_bytes_cleans_temp_and_retries() {
            let owned = tempfile::tempdir().unwrap();
            let engine = SyncEngine::open(owned.path().canonicalize().unwrap()).unwrap();
            let state = engine.state_dir().unwrap();
            let name = format!("{ID}.json");
            for (entries, cut) in [(1, 0), (512, 0), (512, 2 * 32 * 1024 + 71)] {
                legacy_save(&engine, ID, &Manifest::default()).unwrap();
                let old = state.read(&name).unwrap();
                let manifest = representative_manifest(entries);
                validate_manifest(&manifest).unwrap();
                let expected = serde_json::to_vec_pretty(&manifest).unwrap();
                if entries == 1 {
                    assert!(expected.len() < 32 * 1024);
                } else {
                    assert!(expected.len() > cut + 32 * 1024);
                }
                let mut fault = None;
                let writes = storage::durability_writes::Recorder::start();
                let result = storage::atomic_write_with(&state, &name, |writer| {
                    // The existing hook binds an inode. Arm it only once the
                    // real atomic writer has created its owned temporary file.
                    let temporary: Vec<_> = state
                        .entries()
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name())
                        .filter(|name| {
                            name.to_string_lossy().starts_with(".centeralsync-")
                                && name.to_string_lossy().ends_with(".tmp")
                        })
                        .collect();
                    assert_eq!(temporary.len(), 1);
                    let temporary = temporary[0].to_str().unwrap();
                    fault = Some(storage::append_write_fault::Failure::start(
                        &state, temporary, cut,
                    )?);
                    let result = SyncEngine::write_manifest(writer, &manifest);
                    assert!(
                        result.is_err(),
                        "serializer flush reports the write failure"
                    );
                    assert_eq!(state.read(temporary)?, expected[..cut]);
                    result
                });
                assert_eq!(writes.bytes(), cut as u64);
                drop(writes);
                let Err(Error::Io(error)) = result else {
                    panic!("write failure must remain Io")
                };
                assert_eq!(error.kind(), std::io::ErrorKind::Other);
                assert_eq!(
                    error.get_ref().unwrap().to_string(),
                    storage::append_write_fault::MESSAGE
                );
                let counts = fault.as_ref().unwrap().counts();
                assert_eq!(counts.1, 1, "no buffered Drop retry");
                if cut != 0 {
                    assert!(counts.0 >= 2);
                }
                assert_eq!(state.read(&name).unwrap(), old);
                assert_eq!(
                    state.entries().unwrap().count(),
                    1,
                    "failed temp is removed"
                );
                drop(fault);
                engine.save_manifest(ID, &manifest).unwrap();
                assert_eq!(state.read(&name).unwrap(), expected);
                assert_eq!(engine.load_manifest(ID).unwrap(), manifest);
                assert_eq!(state.entries().unwrap().count(), 1);
            }
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R82_SAVER=legacy|candidate selection per fresh release process"]
        fn manifest_save_workload() {
            type Saver = fn(&SyncEngine, &str, &Manifest) -> Result<()>;
            let selection = std::env::var("R82_SAVER").expect("legacy|candidate");
            let save: Saver = match selection.as_str() {
                "legacy" => legacy_save,
                "candidate" => SyncEngine::save_manifest,
                _ => panic!("R82_SAVER must be legacy or candidate"),
            };
            let count = std::env::var("R82_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let manifest = representative_manifest(count);
            let owned = tempfile::tempdir().unwrap();
            let engine = SyncEngine::open(owned.path().canonicalize().unwrap()).unwrap();
            let state = engine.state_dir().unwrap();
            let name = format!("{ID}.json");
            // A small valid prior target avoids allocating a full encoded
            // manifest during setup, which would contaminate both HWM samples.
            storage::atomic_write(&state, &name, b"{\"entries\":{}}").unwrap();
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let setup_status = std::fs::read_to_string("/proc/self/status").unwrap();
            let setup_hwm = setup_status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let writes = storage::durability_writes::Recorder::start();
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            save(&engine, ID, &manifest).unwrap();
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let written = writes.bytes();
            drop(writes);
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let rss = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            // Independent legacy encoding and semantic parsing only after all
            // metrics. Never run the other save implementation in this process.
            let expected = serde_json::to_vec_pretty(&manifest).unwrap();
            let actual = state.read(&name).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::from_slice::<Manifest>(&actual).unwrap(),
                manifest
            );
            assert_eq!(written, expected.len() as u64);
            assert_eq!(state.entries().unwrap().count(), 1);
            println!(
                "saver={selection} entries={count} save_us={} cpu_ticks={cpu} written_bytes={written} output_sha256={} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss}",
                elapsed.as_micros(),
                digest(&actual)
            );
        }
    }

    mod manifest_merger {
        use super::*;

        fn sample(hash: char, revision: u64, origin: &str) -> ManifestEntry {
            let mut value = entry(&hash.to_string().repeat(64), revision, origin);
            value.size = 4096;
            value.object_key = Some(format!("{}-{CHUNK_SIZE}", value.content_hash));
            value
        }

        fn tombstone(revision: u64, origin: &str) -> ManifestEntry {
            ManifestEntry {
                content_hash: String::new(),
                size: 0,
                modified_ms: revision,
                deleted: true,
                origin: origin.into(),
                chunks: 0,
                object_key: None,
            }
        }

        #[test]
        fn borrowed_merge_matches_legacy_for_revision_cross_product() {
            let original = sample('a', 10, "a");
            let mut values = vec![None, Some(original.clone())];
            // Isolate every field in the established tie order, including absence.
            for field in 0..11 {
                let mut value = original.clone();
                match field {
                    0 => value.modified_ms = 9,
                    1 => value.modified_ms = 11,
                    2 => value.origin = "b".into(),
                    3 => value.content_hash = "b".repeat(64),
                    4 => value.deleted = true,
                    5 => value.size += 1,
                    6 => value.chunks += 1,
                    7 => value.object_key = None,
                    8 => value.object_key = Some("z-layout".into()),
                    9 => value.modified_ms = u64::MAX - 1,
                    10 => value.modified_ms = u64::MAX,
                    _ => unreachable!(),
                }
                values.push(Some(value));
            }
            values.push(Some(tombstone(10, "a")));
            let manifests: Vec<Manifest> = values
                .into_iter()
                .map(|value| Manifest {
                    entries: value
                        .map(|value| ("note.txt".into(), value))
                        .into_iter()
                        .collect(),
                })
                .collect();
            for (b, base) in manifests.iter().enumerate() {
                for (l, local) in manifests.iter().enumerate() {
                    for (r, remote) in manifests.iter().enumerate() {
                        for now in [0, 10, u64::MAX] {
                            assert_eq!(
                                merge_manifests(base, local, remote, "local", now),
                                legacy_merge_manifests(base, local, remote, "local", now),
                                "base={b}, local={l}, remote={r}, now={now}",
                            );
                        }
                    }
                }
            }

            let base = Manifest {
                entries: BTreeMap::from([("note.txt".into(), sample('a', u64::MAX, "a"))]),
            };
            let (merged, actions, conflicts) =
                merge_manifests(&base, &Manifest::default(), &base, "local", 0);
            assert_eq!(merged.entries["note.txt"], tombstone(u64::MAX, "local"));
            assert_eq!(actions, vec![Action::DeleteRemote("note.txt".into())]);
            assert_eq!(conflicts, 0);
        }

        #[test]
        fn borrowed_merge_keeps_interleaved_keys_and_action_order() {
            let base = Manifest {
                entries: ["a", "d", "g"]
                    .into_iter()
                    .map(|path| (path.into(), sample('a', 10, "base")))
                    .collect(),
            };
            let local = Manifest {
                entries: ["b", "d", "f", "g", "雪"]
                    .into_iter()
                    .map(|path| {
                        (
                            path.into(),
                            if path == "g" {
                                sample('a', 10, "base")
                            } else {
                                sample('b', 20, "local")
                            },
                        )
                    })
                    .collect(),
            };
            let remote = Manifest {
                entries: ["c", "d", "e", "g", "é"]
                    .into_iter()
                    .map(|path| {
                        (
                            path.into(),
                            if path == "g" {
                                sample('a', 10, "base")
                            } else {
                                sample('c', 30, "remote")
                            },
                        )
                    })
                    .collect(),
            };
            let actual = merge_manifests(&base, &local, &remote, "local", 40);
            assert_eq!(
                actual,
                legacy_merge_manifests(&base, &local, &remote, "local", 40)
            );
            let (merged, actions, conflicts) = actual;
            assert_eq!(
                merged
                    .entries
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["a", "b", "c", "d", "e", "f", "g", "é", "雪"]
            );
            assert_eq!(
                actions,
                vec![
                    Action::DeleteRemote("a".into()),
                    Action::Upload("b".into()),
                    Action::Download("c".into(), "c".repeat(64)),
                    Action::Download("d".into(), "c".repeat(64)),
                    Action::Download("e".into(), "c".repeat(64)),
                    Action::Upload("f".into()),
                    Action::Download("é".into(), "c".repeat(64)),
                    Action::Upload("雪".into()),
                ]
            );
            assert_eq!(conflicts, 1);
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "run one R73_MERGER=legacy|candidate selection per fresh release process"]
        fn manifest_merge_workload() {
            type Merger =
                fn(&Manifest, &Manifest, &Manifest, &str, u64) -> (Manifest, Vec<Action>, usize);
            let selection = std::env::var("R73_MERGER").expect("set R73_MERGER=legacy|candidate");
            let merge: Merger = match selection.as_str() {
                "legacy" => legacy_merge_manifests,
                "candidate" => merge_manifests,
                _ => panic!("R73_MERGER must be legacy or candidate"),
            };
            let count: usize = std::env::var("R73_MANIFEST_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let case = std::env::var("R73_MANIFEST_CASE").unwrap_or_else(|_| "unchanged".into());
            let mixed = match case.as_str() {
                "unchanged" => false,
                "mixed" => true,
                _ => panic!("R73_MANIFEST_CASE must be unchanged or mixed"),
            };
            let path_for = |index| format!("files/item-{index:012}.txt");
            let base = Manifest {
                entries: (0..count)
                    .map(|index| (path_for(index), sample('a', 10, "base")))
                    .collect(),
            };
            let mut local = base.clone();
            let mut remote = base.clone();
            if mixed {
                for index in 0..count {
                    let path = path_for(index);
                    match index % 64 {
                        1 => {
                            local.entries.insert(path, sample('b', 20, "local"));
                        }
                        2 => {
                            remote.entries.insert(path, sample('c', 30, "remote"));
                        }
                        3 => {
                            local.entries.remove(&path);
                        }
                        4 => {
                            remote.entries.insert(path, tombstone(30, "remote"));
                        }
                        5 => {
                            local.entries.insert(path.clone(), sample('b', 20, "local"));
                            remote.entries.insert(path, sample('c', 30, "remote"));
                        }
                        6 => {
                            local.entries.insert(path.clone(), sample('b', 20, "local"));
                            remote.entries.insert(path, sample('b', 20, "local"));
                        }
                        7 => {
                            remote.entries.insert(path, sample('a', 30, "remote"));
                        }
                        _ => {}
                    }
                }
            }
            fn cpu_ticks() -> u64 {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            }
            // Input setup is identical for both selections and outside measurement.
            let before_cpu = cpu_ticks();
            let start = std::time::Instant::now();
            let (merged, actions, conflicts) = merge(&base, &local, &remote, "local", 40);
            let elapsed = start.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap();

            // Validate every entry and ordered action without running the other merger
            // or allocating another whole output tree in this process.
            assert_eq!(merged.entries.len(), count);
            let local_deletion = tombstone(40, "local");
            let mut expected_conflicts = 0;
            let mut actual_actions = actions.iter();
            for (index, (path, value)) in merged.entries.iter().enumerate() {
                assert_eq!(path, &path_for(index));
                let slot = if mixed { index % 64 } else { 0 };
                let expected = match slot {
                    1 | 6 => &local.entries[path],
                    2 | 4 | 5 | 7 => &remote.entries[path],
                    3 => &local_deletion,
                    _ => &base.entries[path],
                };
                assert_eq!(value, expected, "{path}");
                let action = match slot {
                    1 => Some(Action::Upload(path.clone())),
                    2 | 5 => Some(Action::Download(
                        path.clone(),
                        expected.content_hash.clone(),
                    )),
                    3 => Some(Action::DeleteRemote(path.clone())),
                    4 => Some(Action::DeleteLocal(path.clone())),
                    7 => Some(Action::VerifyLocal(path.clone())),
                    _ => None,
                };
                if let Some(action) = action {
                    assert_eq!(actual_actions.next(), Some(&action), "{path}");
                }
                expected_conflicts += usize::from(slot == 5);
            }
            assert!(actual_actions.next().is_none());
            assert_eq!(conflicts, expected_conflicts);
            println!(
                "merger={selection} case={case} entries={count} actions={} conflicts={conflicts} merge_us={} cpu_ticks={cpu} {hwm}",
                actions.len(),
                elapsed.as_micros()
            );
        }

        // Frozen pre-R73 logic: keep both the owned merge and its comparator independent.
        fn legacy_merge_manifests(
            base: &Manifest,
            local_scan: &Manifest,
            remote: &Manifest,
            local_origin: &str,
            now: u64,
        ) -> (Manifest, Vec<Action>, usize) {
            let paths = base
                .entries
                .keys()
                .chain(local_scan.entries.keys())
                .chain(remote.entries.keys())
                .cloned()
                .collect::<BTreeSet<_>>();
            let mut merged = Manifest::default();
            let mut actions = Vec::new();
            let mut conflicts = 0;
            for path in paths {
                let baseline = base.entries.get(&path);
                let mut local = local_scan.entries.get(&path).cloned();
                if local.is_none() {
                    local = baseline.map(|entry| {
                        if entry.deleted {
                            entry.clone()
                        } else {
                            ManifestEntry {
                                content_hash: String::new(),
                                size: 0,
                                modified_ms: now.max(entry.modified_ms.saturating_add(1)),
                                deleted: true,
                                origin: local_origin.into(),
                                chunks: 0,
                                object_key: None,
                            }
                        }
                    });
                }
                let remote_entry = remote.entries.get(&path).cloned();
                let local_changed = local.as_ref() != baseline;
                // A restored or incomplete Provider history must not undo an accepted revision.
                // Keep the actual remote entry below so the winning revision is republished.
                let remote_changed = remote_entry.is_some()
                    && legacy_newest(remote_entry.clone(), baseline.cloned()).as_ref() != baseline;
                let winner = match (local_changed, remote_changed) {
                    (true, true) => {
                        if local != remote_entry {
                            conflicts += 1;
                        }
                        legacy_newest(local.clone(), remote_entry.clone())
                    }
                    (true, false) => local.clone(),
                    (false, true) => remote_entry.clone(),
                    (false, false) => local.clone().or_else(|| remote_entry.clone()),
                };
                let Some(winner) = winner else { continue };
                if Some(&winner) != remote_entry.as_ref() {
                    if winner.deleted {
                        actions.push(Action::DeleteRemote(path.clone()));
                    } else {
                        actions.push(Action::Upload(path.clone()));
                    }
                }
                if Some(&winner) != local.as_ref() {
                    if winner.deleted {
                        // A tombstone for an absent spelling must not resolve and
                        // remove its live case alias on an insensitive filesystem.
                        if local.as_ref().is_some_and(|entry| !entry.deleted) {
                            actions.push(Action::DeleteLocal(path.clone()));
                        }
                    } else if local.as_ref().is_some_and(|entry| {
                        !entry.deleted
                            && entry.content_hash == winner.content_hash
                            && entry.size == winner.size
                    }) {
                        // Metadata and chunk-layout changes do not need a replacement,
                        // but recheck the bytes after network waits before saving state.
                        actions.push(Action::VerifyLocal(path.clone()));
                    } else {
                        actions.push(Action::Download(path.clone(), winner.content_hash.clone()));
                    }
                }
                merged.entries.insert(path, winner);
            }
            (merged, actions, conflicts)
        }

        fn legacy_newest(
            left: Option<ManifestEntry>,
            right: Option<ManifestEntry>,
        ) -> Option<ManifestEntry> {
            match (left, right) {
                (Some(left), Some(right)) => {
                    let left_key = (
                        left.modified_ms,
                        &left.origin,
                        &left.content_hash,
                        left.deleted,
                        left.size,
                        left.chunks,
                        &left.object_key,
                    );
                    let right_key = (
                        right.modified_ms,
                        &right.origin,
                        &right.content_hash,
                        right.deleted,
                        right.size,
                        right.chunks,
                        &right.object_key,
                    );
                    Some(if left_key >= right_key { left } else { right })
                }
                (left, right) => left.or(right),
            }
        }
    }

    #[test]
    fn centeral_request_io_keeps_its_cause_separate_from_provider_denial() {
        let error = centeral_error(centeral_sdk::Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "unexpected end of file",
        )));
        assert!(matches!(&error, Error::CenteralRequestIo(source)
            if source.kind() == std::io::ErrorKind::UnexpectedEof));
        assert_eq!(
            error.to_string(),
            "Centeral request failed: I/O error: unexpected end of file"
        );
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            "unexpected end of file"
        );

        let denial = centeral_error(centeral_sdk::Error::Rejected {
            code: "access_denied".into(),
            message: "Only group admins may change access".into(),
        });
        assert!(matches!(&denial, Error::Centeral(_)));
        assert_eq!(
            denial.to_string(),
            "Centeral rejected the operation: Centeral rejected the request (access_denied): Only group admins may change access"
        );
    }

    #[tokio::test]
    async fn new_space_groups_are_revalidated_before_attachment_persistence() {
        use centeral_sdk::protocol::{
            AppRecord, ConnectionPolicy, GroupMember, GroupRole, Request, ResourceAccessGrant,
            ResourceAccessRecord, ResourceKey, ResourceRecord, Response,
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        type AccessReply = std::result::Result<ResourceAccessRecord, &'static str>;
        struct Discovery {
            account: Arc<Mutex<String>>,
            groups: Arc<Mutex<Vec<GroupRecord>>>,
            resources: Arc<Mutex<BTreeMap<String, ResourceRecord>>>,
            access_overrides: Arc<Mutex<BTreeMap<String, AccessReply>>>,
            change_account_on_groups: Arc<Mutex<Option<String>>>,
            group_reads: Arc<AtomicUsize>,
            resource_lists: Arc<AtomicUsize>,
            access_reads: Arc<AtomicUsize>,
            app_registrations: Arc<AtomicUsize>,
            unexpected: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for Discovery {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                match request {
                    Request::Ping => Response::Pong,
                    Request::GetIdentity => Response::Identity {
                        public_key: self.account.lock().unwrap().clone(),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    Request::ListGroups => {
                        self.group_reads.fetch_add(1, Ordering::SeqCst);
                        if let Some(account) = self.change_account_on_groups.lock().unwrap().take()
                        {
                            *self.account.lock().unwrap() = account;
                        }
                        Response::Groups(self.groups.lock().unwrap().clone())
                    }
                    Request::RegisterApp(registration) => {
                        self.app_registrations.fetch_add(1, Ordering::SeqCst);
                        Response::App(AppRecord {
                            id: app_id.into(),
                            display_name: registration.display_name,
                            protocols: registration.protocols,
                        })
                    }
                    Request::ListResources => {
                        self.resource_lists.fetch_add(1, Ordering::SeqCst);
                        Response::Resources(
                            self.resources.lock().unwrap().values().cloned().collect(),
                        )
                    }
                    Request::RegisterResource(registration) => {
                        let mut resources = self.resources.lock().unwrap();
                        let record = ResourceRecord {
                            key: ResourceKey {
                                app_id: app_id.into(),
                                resource_id: registration.id.clone(),
                            },
                            display_name: registration.display_name,
                            kind: registration.kind,
                            public_key: format!("{:064x}", resources.len() + 1),
                            metadata: registration.metadata,
                        };
                        assert!(!resources.contains_key(&registration.id));
                        resources.insert(registration.id, record.clone());
                        Response::Resource(record)
                    }
                    Request::GetResourceAccess {
                        resource_id,
                        expected_public_key,
                    } => {
                        self.access_reads.fetch_add(1, Ordering::SeqCst);
                        let resources = self.resources.lock().unwrap();
                        let record = resources.get(&resource_id).unwrap();
                        assert_eq!(record.public_key, expected_public_key);
                        if let Some(reply) = self.access_overrides.lock().unwrap().get(&resource_id)
                        {
                            return match reply {
                                Ok(access) => Response::ResourceAccess(access.clone()),
                                Err(message) => Response::Error {
                                    code: "fixture_access".into(),
                                    message: (*message).into(),
                                },
                            };
                        }
                        Response::ResourceAccess(ResourceAccessRecord {
                            key: record.key.clone(),
                            public_key: record.public_key.clone(),
                            can_read: true,
                            can_write: true,
                            grants: vec![ResourceAccessGrant::LocalOwner { can_write: true }],
                        })
                    }
                    _ => {
                        self.unexpected.fetch_add(1, Ordering::SeqCst);
                        Response::Error {
                            code: "fixture".into(),
                            message: "Unexpected request".into(),
                        }
                    }
                }
            }
        }

        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let endpoint = root.join("endpoint.json");
        let config = root.join("config");
        let account = "ab".repeat(32);
        let group = |members: Vec<GroupMember>| GroupRecord {
            id: "group".into(),
            name: "Shared files".into(),
            members,
            resources: vec![],
            created_at: 0,
        };
        let admin = GroupMember {
            public_key: account.to_uppercase(),
            role: GroupRole::Admin,
        };
        let member = GroupMember {
            public_key: account.clone(),
            role: GroupRole::Member,
        };
        let groups = Arc::new(Mutex::new(vec![group(vec![admin.clone()])]));
        let group_reads = Arc::new(AtomicUsize::new(0));
        let resources = Arc::new(Mutex::new(BTreeMap::<String, ResourceRecord>::new()));
        let current_account = Arc::new(Mutex::new(account.clone()));
        let access_overrides = Arc::new(Mutex::new(BTreeMap::new()));
        let change_account_on_groups = Arc::new(Mutex::new(None));
        let resource_lists = Arc::new(AtomicUsize::new(0));
        let access_reads = Arc::new(AtomicUsize::new(0));
        let app_registrations = Arc::new(AtomicUsize::new(0));
        let unexpected = Arc::new(AtomicUsize::new(0));
        let server = centeral_sdk::Server::bind(
            &endpoint,
            Discovery {
                account: current_account.clone(),
                groups: groups.clone(),
                resources: resources.clone(),
                access_overrides: access_overrides.clone(),
                change_account_on_groups: change_account_on_groups.clone(),
                group_reads: group_reads.clone(),
                resource_lists: resource_lists.clone(),
                access_reads: access_reads.clone(),
                app_registrations: app_registrations.clone(),
                unexpected: unexpected.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut server_task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let mut exercise_task = tokio::spawn(async move {
            let mut engine =
                SyncEngine::open_with_endpoint(config.clone(), endpoint.clone()).unwrap();
            // The captured choice was an Admin group; current discovery can change
            // while the ordinary folder chooser is open.
            assert!(can_share_new_space(&groups.lock().unwrap()[0], &account));
            let before = std::fs::read(config.join("config.json")).unwrap();
            for (index, current) in [
                vec![group(vec![member.clone()])],
                vec![group(vec![])],
                vec![group(vec![admin.clone(), admin.clone()])],
                vec![],
            ]
            .into_iter()
            .enumerate()
            {
                *groups.lock().unwrap() = current;
                let chosen = root.join(format!("chosen-{index}"));
                let error = engine
                    .add_set_for_account(
                        &account,
                        "Retained draft",
                        chosen.clone(),
                        vec!["group".into()],
                    )
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("requires group admin access"));
                assert!(error.to_string().contains("Deselect unsupported groups"));
                assert!(engine.sets().is_empty());
                assert!(SyncEngine::open(config.clone()).unwrap().sets().is_empty());
                assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
                assert!(
                    !chosen.exists(),
                    "validation must precede creating the chosen folder"
                );
                assert_eq!(group_reads.load(Ordering::SeqCst), index + 1);
            }
            *groups.lock().unwrap() = vec![group(vec![admin.clone()])];
            let awaiting_review = engine
                .add_set_for_account(
                    &account,
                    "Shared",
                    root.join("shared"),
                    vec!["group".into()],
                )
                .await
                .unwrap_err();
            assert!(
                matches!(awaiting_review, Error::SharingReviewRequired { ref group_id } if group_id == "group")
            );
            assert!(engine.sets().is_empty());
            let pending = engine.pending_creations().unwrap()[0].clone();
            assert!(pending.ready_for_sharing());
            // Supply an already-reviewed grant as fixture state. This checks the
            // creation gate, not the separate atomic sharing API or review UI.
            groups.lock().unwrap()[0].resources = resources
                .lock()
                .unwrap()
                .values()
                .map(|record| record.key.clone())
                .collect();
            let shared = engine.retry_creation(&pending).await.unwrap();
            assert_eq!(shared.group_ids, ["group"]);
            assert_eq!(shared.account_id.as_deref(), Some(account.as_str()));
            let reads_after_shared = group_reads.load(Ordering::SeqCst);
            *groups.lock().unwrap() = vec![group(vec![member])];
            let private = engine
                .add_set_for_account(&account, "Own devices", root.join("private"), vec![])
                .await
                .unwrap();
            assert!(private.group_ids.is_empty());
            assert_eq!(group_reads.load(Ordering::SeqCst), reads_after_shared);

            // Existing spaces retain their separate attachment/reuse contract.
            let available = AvailableSet {
                can_write: None,
                id: "c".repeat(32),
                name: "Existing".into(),
                account_id: account.clone(),
            };
            for (index, (id, kind)) in [
                (files_resource(&available.id), ResourceKind::Hyperdrive),
                (manifest_resource(&available.id), ResourceKind::KeyValue),
                (entries_resource(&available.id), ResourceKind::AppendOnlyLog),
            ]
            .into_iter()
            .enumerate()
            {
                resources.lock().unwrap().insert(
                    id.clone(),
                    ResourceRecord {
                        key: ResourceKey {
                            app_id: APP_ID.into(),
                            resource_id: id,
                        },
                        display_name: "Existing resource".into(),
                        kind,
                        public_key: format!("{:064x}", index + 100),
                        metadata: BTreeMap::from([(
                            "centeralsync.set_id".into(),
                            available.id.clone(),
                        )]),
                    },
                );
            }
            let access_for = |id: &str, can_read, can_write| {
                let record = resources.lock().unwrap()[id].clone();
                ResourceAccessRecord {
                    key: record.key,
                    public_key: record.public_key,
                    can_read,
                    can_write,
                    grants: vec![ResourceAccessGrant::LocalOwner { can_write }],
                }
            };
            let resources_before = resources.lock().unwrap().clone();
            let config_before_discovery = std::fs::read(config.join("config.json")).unwrap();
            let sets_before_discovery = engine.sets().to_vec();
            let lists_before = resource_lists.load(Ordering::SeqCst);
            let registrations_before = app_registrations.load(Ordering::SeqCst);
            let reads_before = access_reads.load(Ordering::SeqCst);
            let discovered = engine.discover().await.unwrap();
            assert_eq!(discovered.account_id, account);
            assert_eq!(discovered.available.len(), 1);
            let captured = discovered.available[0].clone();
            assert_eq!(captured.id, available.id);
            assert_eq!(captured.can_write, Some(true));
            assert_eq!(access_reads.load(Ordering::SeqCst) - reads_before, 3);
            let entries_id = entries_resource(&available.id);
            let files_id = files_resource(&available.id);
            let manifest_id = manifest_resource(&available.id);
            for (can_read, can_write, expected) in [(true, false, Some(false)), (false, true, None)]
            {
                access_overrides.lock().unwrap().insert(
                    entries_id.clone(),
                    Ok(access_for(&entries_id, can_read, can_write)),
                );
                let reads_before = access_reads.load(Ordering::SeqCst);
                let discovery = engine.discover().await.unwrap();
                assert_eq!(
                    discovery.available.first().and_then(|set| set.can_write),
                    expected
                );
                assert_eq!(discovery.available.len(), usize::from(expected.is_some()));
                assert_eq!(access_reads.load(Ordering::SeqCst) - reads_before, 3);
                assert_eq!(*resources.lock().unwrap(), resources_before);
                assert_eq!(
                    std::fs::read(config.join("config.json")).unwrap(),
                    config_before_discovery
                );
            }
            access_overrides.lock().unwrap().clear();
            for id in [&entries_id, &files_id, &manifest_id] {
                let access = access_for(id, true, false);
                access_overrides
                    .lock()
                    .unwrap()
                    .insert(id.clone(), Ok(access));
            }
            let reads_before = access_reads.load(Ordering::SeqCst);
            let read_only = engine.discover().await.unwrap();
            assert_eq!(read_only.available.len(), 1);
            assert_eq!(read_only.available[0].can_write, Some(false));
            assert_eq!(access_reads.load(Ordering::SeqCst) - reads_before, 3);
            access_overrides.lock().unwrap().clear();
            let missing = resources.lock().unwrap().remove(&files_id).unwrap();
            let reads_before = access_reads.load(Ordering::SeqCst);
            assert!(engine.discover().await.unwrap().available.is_empty());
            assert_eq!(access_reads.load(Ordering::SeqCst), reads_before);
            resources.lock().unwrap().insert(files_id.clone(), missing);

            let mut wrong_key = access_for(&manifest_id, true, true);
            wrong_key.key.app_id = "other.application".into();
            let mut wrong_public_key = access_for(&manifest_id, true, true);
            wrong_public_key.public_key = "ef".repeat(32);
            for reply in [
                Ok(wrong_key),
                Ok(wrong_public_key),
                Err("access query unavailable"),
            ] {
                access_overrides
                    .lock()
                    .unwrap()
                    .insert(manifest_id.clone(), reply);
                assert!(matches!(engine.discover().await, Err(Error::Centeral(_))));
                assert_eq!(*resources.lock().unwrap(), resources_before);
                assert_eq!(
                    std::fs::read(config.join("config.json")).unwrap(),
                    config_before_discovery
                );
            }
            access_overrides.lock().unwrap().clear();
            resources.lock().unwrap().get_mut(&files_id).unwrap().kind = ResourceKind::KeyValue;
            assert!(matches!(engine.discover().await, Err(Error::Centeral(_))));
            resources.lock().unwrap().get_mut(&files_id).unwrap().kind = ResourceKind::Hyperdrive;

            // An unreadable member must not hide a later identity/query failure.
            assert!(entries_id < manifest_id);
            access_overrides.lock().unwrap().insert(
                entries_id.clone(),
                Ok(access_for(&entries_id, false, false)),
            );
            access_overrides
                .lock()
                .unwrap()
                .insert(manifest_id.clone(), Err("later access query unavailable"));
            assert!(matches!(engine.discover().await, Err(Error::Centeral(_))));
            access_overrides.lock().unwrap().clear();
            *change_account_on_groups.lock().unwrap() = Some("cd".repeat(32));
            assert!(matches!(
                engine.discover().await,
                Err(Error::AccountMismatch { expected, actual })
                    if expected == account && actual == "cd".repeat(32)
            ));
            *current_account.lock().unwrap() = account.clone();
            assert_eq!(resource_lists.load(Ordering::SeqCst) - lists_before, 11);
            assert_eq!(
                app_registrations.load(Ordering::SeqCst) - registrations_before,
                11
            );
            assert_eq!(*resources.lock().unwrap(), resources_before);
            assert_eq!(engine.sets(), sets_before_discovery);
            assert_eq!(
                std::fs::read(config.join("config.json")).unwrap(),
                config_before_discovery
            );

            // Captured write access is presentation context, not attach authority.
            let read_only_access = access_for(&files_id, true, false);
            access_overrides
                .lock()
                .unwrap()
                .insert(files_id.clone(), Ok(read_only_access));
            let refused_root = root.join("snapshot-does-not-authorize");
            let refused = engine
                .attach_set_for_account(&captured, "Existing", refused_root.clone(), vec![])
                .await
                .unwrap_err();
            assert!(refused.to_string().contains("read-only"));
            assert!(!refused_root.exists());
            assert_eq!(engine.sets(), sets_before_discovery);
            assert_eq!(
                std::fs::read(config.join("config.json")).unwrap(),
                config_before_discovery
            );
            assert_eq!(*resources.lock().unwrap(), resources_before);
            access_overrides.lock().unwrap().clear();
            let reads_before_attachment = group_reads.load(Ordering::SeqCst);

            // Existing attachment has a previously approved complete group grant.
            let existing_keys = resources
                .lock()
                .unwrap()
                .values()
                .filter(|record| record.metadata.get("centeralsync.set_id") == Some(&available.id))
                .map(|record| record.key.clone())
                .collect::<Vec<_>>();
            groups.lock().unwrap()[0].resources.extend(existing_keys);
            let attached = engine
                .attach_set_for_account(
                    &available,
                    "Existing",
                    root.join("attached"),
                    vec!["group".into()],
                )
                .await
                .unwrap();
            let reused = engine
                .attach_set_for_account(
                    &available,
                    "Ignored replacement",
                    root.join("attached"),
                    vec![],
                )
                .await
                .unwrap();
            assert_eq!(attached, reused);
            assert_eq!(
                group_reads.load(Ordering::SeqCst),
                reads_before_attachment + 1,
                "new attachment checks existing grants once; active reuse does not reconfigure them"
            );
            assert_eq!(engine.sets(), &[shared, private, attached]);
            assert_eq!(
                SyncEngine::open(config.clone()).unwrap().sets(),
                engine.sets()
            );
            assert_eq!(
                unexpected.load(Ordering::SeqCst),
                0,
                "no data or implicit grant requests are expected"
            );
        });
        let exercise =
            tokio::time::timeout(std::time::Duration::from_secs(30), &mut exercise_task).await;
        if exercise.is_err() {
            exercise_task.abort();
            let _ = exercise_task.await;
        }
        let _ = stop.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        exercise
            .expect("ordinary local discovery and attachment test timed out")
            .expect("group exercise panicked");
        shutdown
            .expect("owned fixture did not close normally")
            .expect("owned fixture panicked")
            .expect("owned fixture failed");
    }

    #[tokio::test]
    async fn embedded_endpoint_does_not_follow_a_restarted_provider() {
        use centeral_sdk::protocol::{ConnectionPolicy, Request, Response};

        struct Identity(&'static str);
        impl centeral_sdk::Handler for Identity {
            async fn handle(&self, _: &str, request: Request) -> Response {
                match request {
                    Request::GetIdentity => Response::Identity {
                        public_key: self.0.repeat(64),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    _ => Response::Pong,
                }
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let endpoint_path = directory.path().join("endpoint.json");
        let server = centeral_sdk::Server::bind(&endpoint_path, Identity("a"))
            .await
            .unwrap();
        let endpoint: centeral_sdk::Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
        let engine =
            SyncEngine::open_with_provider_endpoint(directory.path().join("config"), endpoint)
                .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let client = engine.connect_client().await?;
            client_account(&client).await
        })
        .await;
        let _ = stop.send(());
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), &mut task).await;
        if joined.is_err() {
            task.abort();
            let _ = task.await;
        }
        assert_eq!(first.unwrap().unwrap(), "a".repeat(64));
        joined.unwrap().unwrap().unwrap();

        // Normal shutdown and startup replace the endpoint file. The embedded
        // engine must refuse the old generation; the path-based API may reopen.
        let server = centeral_sdk::Server::bind(&endpoint_path, Identity("b"))
            .await
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let exchange = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let refused = engine.connect_client().await.is_err();
            let replacement = SyncEngine::open_with_endpoint(
                directory.path().join("config"),
                endpoint_path.clone(),
            )?;
            let client = replacement.connect_client().await?;
            Ok::<_, Error>((refused, client_account(&client).await?))
        })
        .await;
        let _ = stop.send(());
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), &mut task).await;
        if joined.is_err() {
            task.abort();
            let _ = task.await;
        }
        assert_eq!(exchange.unwrap().unwrap(), (true, "b".repeat(64)));
        joined.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn selected_app_identity_registers_resources_in_matching_provider_namespace() {
        let expected_app_id = if cfg!(feature = "qa-app-id") {
            "com.smallthingz.centeralsync.qa"
        } else {
            "com.smallthingz.centeralsync"
        };
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let config = tempfile::tempdir().unwrap();
        let engine =
            SyncEngine::open_with_endpoint(config.path().to_owned(), endpoint.clone()).unwrap();
        let server_task = tokio::spawn(server.run());
        let exchange = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let client = engine
                .connect_client()
                .await
                .map_err(|error| error.to_string())?;
            register(&client).await.map_err(|error| error.to_string())?;
            let resource = client
                .register_resource(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "Variant contract",
                    ResourceKind::KeyValue,
                    BTreeMap::new(),
                )
                .await
                .map_err(|error| error.to_string())?;
            if resource.key.app_id != expected_app_id {
                return Err(format!(
                    "Registered resource used the wrong app ID: {:?}",
                    resource.key
                ));
            }
            let observer = Client::connect_to(expected_app_id, &endpoint)
                .await
                .map_err(|error| error.to_string())?;
            let discovered = observer
                .list_resources()
                .await
                .map_err(|error| error.to_string())?;
            if discovered.len() != 1
                || discovered[0].key.app_id != expected_app_id
                || discovered[0].key.resource_id != "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            {
                return Err(format!(
                    "Expected app namespace did not discover its resource: {discovered:?}"
                ));
            }
            Ok::<(), String>(())
        })
        .await;
        server_task.abort();
        let shutdown = tokio::time::timeout(std::time::Duration::from_secs(3), server_task).await;
        // Preserve the exchange failure even if bounded cleanup also fails.
        exchange
            .expect("variant IPC exchange timed out")
            .expect("variant IPC exchange failed");
        let joined = shutdown.expect("owned Provider server did not stop");
        match joined {
            Ok(result) => result.expect("owned Provider server returned an error"),
            Err(error) => assert!(
                error.is_cancelled(),
                "owned Provider server failed: {error}"
            ),
        }
    }

    fn entry(hash: &str, modified_ms: u64, origin: &str) -> ManifestEntry {
        ManifestEntry {
            content_hash: hash.into(),
            size: 1,
            modified_ms,
            deleted: false,
            origin: origin.into(),
            chunks: 1,
            object_key: None,
        }
    }

    #[tokio::test]
    async fn remote_log_budget_refuses_partial_and_late_eof_then_allows_complete_retry() {
        use std::cell::{Cell, RefCell};
        use std::time::Duration;

        let initial = Manifest {
            entries: BTreeMap::from([("kept.txt".into(), valid_entry(b"kept", 1, "a"))]),
        };
        let initial_before = initial.clone();
        let newest_note = valid_entry(b"new note", 20, "b");
        let other = valid_entry(b"other", 30, "c");
        let encode = |path: &str, entry: ManifestEntry| {
            serde_json::to_vec(&EntryRecord {
                path: path.into(),
                entry,
            })
            .unwrap()
        };
        let records = [
            encode("note.txt", newest_note.clone()),
            encode("note.txt", valid_entry(b"old note", 10, "a")),
            encode("other.txt", other.clone()),
        ];

        // Both a continuing live tail and an EOF arriving at the deadline refuse
        // the accumulated prefix. The fake reader is bounded to exactly two calls.
        for nonempty_at_deadline in [false, true] {
            let elapsed = Cell::new(Duration::ZERO);
            let calls = Cell::new(0);
            let result = read_remote_log_with(
                initial.clone(),
                |offset, limit| {
                    assert_eq!(limit, 8);
                    assert_eq!(offset, calls.get());
                    assert!(calls.get() < 2);
                    calls.set(calls.get() + 1);
                    elapsed.set(elapsed.get() + Duration::from_secs(30));
                    std::future::ready(Ok(if offset == 0 || nonempty_at_deadline {
                        vec![records[0].clone()]
                    } else {
                        Vec::new()
                    }))
                },
                || elapsed.get(),
            )
            .await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("did not finish within 60 seconds")
            );
            assert_eq!(calls.get(), 2);
            assert_eq!(initial, initial_before);
        }

        let calls = Cell::new(0);
        let expired = read_remote_log_with(
            initial.clone(),
            |_, _| {
                calls.set(calls.get() + 1);
                std::future::ready(Ok(Vec::new()))
            },
            || REMOTE_LOG_READ_BUDGET,
        )
        .await;
        assert!(expired.is_err());
        assert_eq!(calls.get(), 0);

        // A fresh complete retry starts at zero, keeps legacy/disjoint entries,
        // and reduces older records without changing the winner.
        let elapsed = Cell::new(Duration::ZERO);
        let offsets = RefCell::new(Vec::new());
        let complete = read_remote_log_with(
            initial.clone(),
            |offset, limit| {
                assert_eq!(limit, 8);
                offsets.borrow_mut().push(offset);
                elapsed.set(elapsed.get() + Duration::from_secs(10));
                std::future::ready(Ok(records
                    .get(offset as usize)
                    .cloned()
                    .into_iter()
                    .collect()))
            },
            || elapsed.get(),
        )
        .await
        .unwrap();
        let mut expected = initial.clone();
        expected.entries.insert("note.txt".into(), newest_note);
        expected.entries.insert("other.txt".into(), other);
        assert_eq!(complete, expected);
        assert_eq!(*offsets.borrow(), [0, 1, 2, 3]);
        assert_eq!(initial, initial_before);

        // Codec/cardinality failures and request errors still fail rather than
        // becoming an empty or partial view.
        for invalid in [
            vec![vec![b'x'; MAX_ENTRY_RECORD_BYTES + 1]],
            vec![b"{".to_vec()],
            vec![records[0].clone(); REMOTE_LOG_READ_BATCH as usize + 1],
        ] {
            let calls = Cell::new(0);
            let result = read_remote_log_with(
                initial.clone(),
                |_, _| {
                    let call = calls.get();
                    assert!(call < 2);
                    calls.set(call + 1);
                    std::future::ready(Ok(if call == 0 {
                        invalid.clone()
                    } else {
                        Vec::new()
                    }))
                },
                || Duration::ZERO,
            )
            .await;
            assert!(result.is_err());
        }
        let denied = read_remote_log_with(
            initial.clone(),
            |_, _| std::future::ready(Err(Error::Centeral("fixture permission denied".into()))),
            || Duration::ZERO,
        )
        .await;
        assert!(
            denied
                .unwrap_err()
                .to_string()
                .contains("fixture permission denied")
        );
        assert_eq!(initial, initial_before);
    }

    #[tokio::test]
    async fn remote_log_batches_preserve_short_pages_and_validate_each_record() {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;
        use std::time::Duration;

        let initial = Manifest {
            entries: BTreeMap::from([("kept.txt".into(), valid_entry(b"kept", 1, "a"))]),
        };
        let initial_before = initial.clone();
        let encode = |path: &str, entry: ManifestEntry| {
            serde_json::to_vec(&EntryRecord {
                path: path.into(),
                entry,
            })
            .unwrap()
        };
        let newest_note = valid_entry(b"new note", 20, "b");
        let other = valid_entry(b"other", 30, "c");
        let tail = valid_entry(b"tail", 40, "d");
        let mut expected = initial.clone();
        expected
            .entries
            .insert("note.txt".into(), newest_note.clone());
        expected.entries.insert("other.txt".into(), other.clone());
        expected.entries.insert("tail.txt".into(), tail.clone());
        let mut first_page = vec![encode("note.txt", newest_note.clone())];
        for index in 0..7 {
            let path = format!("filler-{index}.txt");
            let entry = valid_entry(b"filler", index + 1, "a");
            expected.entries.insert(path.clone(), entry.clone());
            first_page.push(encode(&path, entry));
        }
        let pages = RefCell::new(VecDeque::from([
            first_page,
            vec![
                encode("note.txt", valid_entry(b"old note", 10, "a")),
                encode("other.txt", other),
            ],
            vec![encode("tail.txt", tail)],
            Vec::new(),
        ]));
        let offsets = RefCell::new(Vec::new());
        let elapsed = Cell::new(Duration::ZERO);
        let complete = read_remote_log_with(
            initial.clone(),
            |offset, limit| {
                let calls = offsets.borrow().len();
                assert!(
                    calls < 4,
                    "the finite history ends with an explicit empty page"
                );
                assert_eq!(offset, [0, 8, 10, 11][calls]);
                assert_eq!(limit, 8);
                offsets.borrow_mut().push(offset);
                elapsed.set(elapsed.get() + Duration::from_secs(1));
                std::future::ready(Ok(pages.borrow_mut().pop_front().unwrap()))
            },
            || elapsed.get(),
        )
        .await
        .unwrap();
        assert_eq!(complete, expected);
        assert_eq!(*offsets.borrow(), [0, 8, 10, 11]);
        assert!(pages.borrow().is_empty());
        assert_eq!(initial, initial_before);

        // A valid first record never hides a malformed or oversized later record.
        // Neither failure may be returned as a successful partial manifest.
        for invalid in [b"{".to_vec(), vec![b'x'; MAX_ENTRY_RECORD_BYTES + 1]] {
            let calls = Cell::new(0);
            let result = read_remote_log_with(
                initial.clone(),
                |offset, limit| {
                    assert_eq!(calls.get(), 0, "invalid data stops before another request");
                    assert_eq!(offset, 0);
                    assert_eq!(limit, 8);
                    calls.set(1);
                    std::future::ready(Ok(vec![
                        encode("note.txt", newest_note.clone()),
                        invalid.clone(),
                    ]))
                },
                || Duration::ZERO,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls.get(), 1);
            assert_eq!(initial, initial_before);
        }
    }

    #[test]
    fn normalized_baseline_spelling_survives_retry_reopen_and_local_edits() {
        const SET: &str = "0123456789abcdef0123456789abcdef";
        const RAW: &str = "Cafe\u{301}/note.txt";
        const SAVED: &str = "Café/note.txt";
        let owned = tempfile::tempdir().unwrap();
        let root_path = owned.path().join("root");
        let state_path = owned.path().join("state");
        std::fs::create_dir_all(root_path.join("Cafe\u{301}")).unwrap();
        std::fs::create_dir(&state_path).unwrap();
        std::fs::write(root_path.join(RAW), b"original").unwrap();
        let root = storage::directory(&root_path, false).unwrap();
        let state = storage::directory(&state_path, false).unwrap();
        let baseline = Manifest {
            entries: BTreeMap::from([(SAVED.into(), valid_entry(b"original", 1, "a"))]),
        };
        let fresh_scan = || {
            let scanned = scan_directory(&root, "b").unwrap();
            assert_eq!(scanned.entries.len(), 1);
            // Model a filesystem which enumerates NFD after NFC publication.
            // Content and metadata come from a real owned file. The lookup
            // observation below is modeled; this is not HFS+ runtime coverage.
            Manifest {
                entries: BTreeMap::from([(
                    RAW.into(),
                    scanned.entries.into_values().next().unwrap(),
                )]),
            }
        };
        let project = |raw: &mut Manifest, saved: &Manifest| {
            reconcile_baseline_spellings_with(
                raw,
                saved,
                |_, _| panic!("the unchanged filename needs no separate identity lookup"),
                |actual, requested| {
                    assert_eq!((actual, requested), ("Cafe\u{301}", "Café"));
                    Ok(true) // Modeled same-directory alias, not HFS+ runtime.
                },
            )
            .unwrap();
        };
        let before_projection = fresh_scan();
        let (_, old_actions, _) =
            merge_manifests(&baseline, &before_projection, &baseline, "b", 10);
        assert!(old_actions.contains(&Action::DeleteRemote(SAVED.into())));
        assert!(old_actions.contains(&Action::Upload(RAW.into())));

        for now in [10, 20] {
            let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            progress.recover(&root).unwrap();
            let mut raw = fresh_scan();
            project(&mut raw, &baseline);
            assert_eq!(
                raw.entries.keys().map(String::as_str).collect::<Vec<_>>(),
                [SAVED]
            );
            let mut local = raw.clone();
            preserve_unchanged_metadata(&mut local, &baseline).unwrap();
            progress
                .observe(&mut local, &raw, &baseline, "b", now)
                .unwrap();
            let (merged, actions, conflicts) =
                merge_manifests(&baseline, &local, &baseline, "b", now);
            assert_eq!(merged, baseline);
            assert!(actions.is_empty());
            assert_eq!(conflicts, 0);
            assert!(outgoing_records(&merged, &baseline).unwrap().is_empty());
        }

        std::fs::write(root_path.join(RAW), b"edited while offline").unwrap();
        let mut first_observed = None;
        for now in [30, 40] {
            // Dropping and reopening really reloads the first attempt's durable
            // observation. Both raw and local inputs must use the projected key.
            let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            progress.recover(&root).unwrap();
            let mut raw = fresh_scan();
            project(&mut raw, &baseline);
            assert_eq!(
                raw.entries[SAVED].content_hash,
                digest(b"edited while offline")
            );
            let mut local = raw.clone();
            preserve_unchanged_metadata(&mut local, &baseline).unwrap();
            progress
                .observe(&mut local, &raw, &baseline, "b", now)
                .unwrap();
            let (merged, actions, conflicts) =
                merge_manifests(&baseline, &local, &baseline, "b", now);
            assert_eq!(actions, [Action::Upload(SAVED.into())]);
            assert_eq!(conflicts, 0);
            assert!(!merged.entries[SAVED].deleted);
            assert!(!merged.entries.contains_key(RAW));
            let records = outgoing_records(&merged, &baseline).unwrap();
            assert_eq!(records.len(), 1);
            let record: EntryRecord = serde_json::from_slice(&records[0]).unwrap();
            assert_eq!(record.path, SAVED);
            assert_eq!(record.entry.content_hash, digest(b"edited while offline"));
            if let Some(previous) = &first_observed {
                assert_eq!(&merged, previous);
            } else {
                first_observed = Some(merged);
            }
        }

        // A reversion after an interrupted publication is still new local
        // intent, rather than an unchanged baseline or a synthetic deletion.
        std::fs::write(root_path.join(RAW), b"original").unwrap();
        let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
        progress.recover(&root).unwrap();
        let mut raw = fresh_scan();
        project(&mut raw, &baseline);
        let mut local = raw.clone();
        preserve_unchanged_metadata(&mut local, &baseline).unwrap();
        progress
            .observe(&mut local, &raw, &baseline, "b", 50)
            .unwrap();
        let (finished, actions, _) = merge_manifests(&baseline, &local, &baseline, "b", 50);
        assert_eq!(actions, [Action::Upload(SAVED.into())]);
        assert_eq!(finished.entries[SAVED].content_hash, digest(b"original"));
        assert!(
            finished.entries[SAVED].modified_ms
                > first_observed.as_ref().unwrap().entries[SAVED].modified_ms
        );
        progress.finish(&finished).unwrap();
        storage::atomic_write(
            &state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&finished).unwrap(),
        )
        .unwrap();
        progress.clear().unwrap();
        drop(progress);
        let saved: Manifest = serde_json::from_slice(
            &storage::read_optional(&state, &format!("{SET}.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        for now in [60, 70] {
            let mut progress = applied::Progress::open(&state, SET, &root, &saved).unwrap();
            progress.recover(&root).unwrap();
            let mut raw = fresh_scan();
            project(&mut raw, &saved);
            let mut local = raw.clone();
            preserve_unchanged_metadata(&mut local, &saved).unwrap();
            progress
                .observe(&mut local, &raw, &saved, "b", now)
                .unwrap();
            let (merged, actions, conflicts) = merge_manifests(&saved, &local, &saved, "b", now);
            assert_eq!(merged, saved);
            assert!(actions.is_empty());
            assert_eq!(conflicts, 0);
            assert!(outgoing_records(&merged, &saved).unwrap().is_empty());
        }
        assert_eq!(std::fs::read(root_path.join(RAW)).unwrap(), b"original");
    }

    #[test]
    fn baseline_spelling_reconciliation_preserves_renames_tombstones_and_collisions() {
        const RAW: &str = "Cafe\u{301}/note.txt";
        const SAVED: &str = "Café/note.txt";
        let live = valid_entry(b"original", 1, "a");
        let mut deleted = live.clone();
        deleted.deleted = true;
        deleted.content_hash.clear();
        deleted.size = 0;
        deleted.chunks = 0;
        deleted.object_key = None;
        let baseline = Manifest {
            entries: BTreeMap::from([(SAVED.into(), live.clone()), (RAW.into(), deleted.clone())]),
        };
        let original_baseline = baseline.clone();
        let mut raw = Manifest {
            entries: BTreeMap::from([(RAW.into(), live.clone())]),
        };
        reconcile_baseline_spellings_with(
            &mut raw,
            &baseline,
            |_, _| panic!("the filename is unchanged"),
            |actual, requested| {
                assert_eq!((actual, requested), ("Cafe\u{301}", "Café"));
                Ok(true) // Modeled same-directory alias, not a second entry.
            },
        )
        .unwrap();
        assert_eq!(raw.entries, BTreeMap::from([(SAVED.into(), live.clone())]));
        assert_eq!(baseline, original_baseline);
        assert!(baseline.entries[RAW].deleted);

        let tombstones = Manifest {
            entries: BTreeMap::from([(SAVED.into(), deleted)]),
        };
        let mut recreated = Manifest {
            entries: BTreeMap::from([(RAW.into(), live.clone())]),
        };
        let untouched = recreated.clone();
        reconcile_baseline_spellings_with(
            &mut recreated,
            &tombstones,
            |_, _| panic!("a tombstone must not choose a live file's spelling"),
            |_, _| panic!("a tombstone must not choose a live directory's spelling"),
        )
        .unwrap();
        assert_eq!(recreated, untouched);

        // Recovery overlays can contain two live baseline spellings until a
        // recorded deletion is observed. A third equivalent raw spelling must
        // remain unchanged rather than select either candidate.
        let ambiguous = Manifest {
            entries: BTreeMap::from([
                ("Café/résumé.txt".into(), live.clone()),
                ("Cafe\u{301}/résumé.txt".into(), live.clone()),
            ]),
        };
        let mut unresolved = Manifest {
            entries: BTreeMap::from([(
                "Cafe\u{301}/re\u{301}sume\u{301}.txt".into(),
                live.clone(),
            )]),
        };
        let unresolved_before = unresolved.clone();
        reconcile_baseline_spellings_with(
            &mut unresolved,
            &ambiguous,
            |_, _| panic!("an ambiguous baseline must not select a file spelling"),
            |_, _| panic!("an ambiguous baseline must not select a directory spelling"),
        )
        .unwrap();
        assert_eq!(unresolved, unresolved_before);

        let mut distinct = Manifest {
            entries: BTreeMap::from([
                (RAW.into(), live.clone()),
                (SAVED.into(), valid_entry(b"another ordinary file", 2, "b")),
            ]),
        };
        let before = distinct.clone();
        assert!(
            reconcile_baseline_spellings_with(
                &mut distinct,
                &baseline,
                |_, _| panic!("duplicate entries must be rejected before file lookup"),
                |_, _| panic!("duplicate entries must be rejected before directory lookup"),
            )
            .is_err()
        );
        assert_eq!(distinct, before);
        let mut failed = untouched.clone();
        assert!(
            reconcile_baseline_spellings_with(
                &mut failed,
                &baseline,
                |_, _| panic!("the filename is unchanged"),
                |_, _| Err(Error::Centeral("modeled changed directory identity".into())),
            )
            .is_err()
        );
        assert_eq!(failed, untouched);

        let owned = tempfile::tempdir().unwrap();
        let root_path = owned.path().canonicalize().unwrap();
        std::fs::create_dir(root_path.join("Cafe\u{301}")).unwrap();
        std::fs::write(root_path.join(RAW), b"original").unwrap();
        let root = storage::directory(&root_path, false).unwrap();
        let scanned = scan_directory(&root, "b").unwrap();
        let actual_path = scanned.entries.keys().next().unwrap().clone();
        let mut native = scanned.clone();
        let resolves_same = match storage::read(&root, SAVED) {
            Ok(file) => {
                let requested = file.metadata().unwrap();
                let actual = storage::read(&root, &actual_path)
                    .unwrap()
                    .metadata()
                    .unwrap();
                assert_eq!(
                    (requested.dev(), requested.ino()),
                    (actual.dev(), actual.ino())
                );
                true
            }
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("{error}"),
        };
        reconcile_baseline_spellings(&root, &mut native, &baseline).unwrap();
        if resolves_same {
            assert!(native.entries.contains_key(SAVED));
        } else {
            // On Linux/NTFS with distinct NFC/NFD names, the missing saved
            // spelling is an ordinary real rename. Do not silently undo it.
            assert_eq!(native, scanned);
            let (merged, actions, _) = merge_manifests(&baseline, &native, &baseline, "b", 10);
            assert!(merged.entries[SAVED].deleted);
            assert!(actions.contains(&Action::Upload(actual_path)));

            // An old empty directory can remain after an ordinary move to a
            // distinct normalization spelling. It is absent from the file
            // scan, so different directory IDs mean non-alias at this seam.
            // Later physical recase collision guards remain unchanged; this
            // does not assert end-to-end Sync success with both names present.
            std::fs::create_dir(root_path.join("Café")).unwrap();
            let old_directory = root.open_dir_nofollow("Café").unwrap();
            let new_directory = root.open_dir_nofollow("Cafe\u{301}").unwrap();
            let old_identity = old_directory.dir_metadata().unwrap();
            let new_identity = new_directory.dir_metadata().unwrap();
            assert_ne!(
                (old_identity.dev(), old_identity.ino()),
                (new_identity.dev(), new_identity.ino())
            );
            assert!(storage::read_optional(&root, SAVED).unwrap().is_none());
            let mut with_empty_old = scan_directory(&root, "b").unwrap();
            let unchanged = with_empty_old.clone();
            reconcile_baseline_spellings(&root, &mut with_empty_old, &baseline).unwrap();
            assert_eq!(with_empty_old, unchanged);
            let (_, actions, _) = merge_manifests(&baseline, &with_empty_old, &baseline, "b", 11);
            assert!(actions.contains(&Action::DeleteRemote(SAVED.into())));
            assert!(actions.contains(&Action::Upload(RAW.into())));
            assert_eq!(std::fs::read(root_path.join(RAW)).unwrap(), b"original");
        }
        assert_eq!(std::fs::read(root_path.join(RAW)).unwrap(), b"original");

        std::fs::create_dir(root_path.join("Docs")).unwrap();
        std::fs::write(root_path.join("Docs/note.txt"), b"case rename").unwrap();
        let case_before = Manifest {
            entries: BTreeMap::from([(
                "Docs/note.txt".into(),
                valid_entry(b"case rename", 1, "a"),
            )]),
        };
        rename_fixture_case(&root_path, "Docs", "docs");
        let mut case_after = Manifest {
            entries: BTreeMap::from([(
                "docs/note.txt".into(),
                valid_entry(b"case rename", 2, "b"),
            )]),
        };
        let case_untouched = case_after.clone();
        reconcile_baseline_spellings(&root, &mut case_after, &case_before).unwrap();
        assert_eq!(case_after, case_untouched);
        let (_, actions, _) = merge_manifests(&case_before, &case_after, &case_before, "b", 10);
        assert!(actions.contains(&Action::DeleteRemote("Docs/note.txt".into())));
        assert!(actions.contains(&Action::Upload("docs/note.txt".into())));
        assert_eq!(
            std::fs::read(root_path.join("docs/note.txt")).unwrap(),
            b"case rename"
        );

        let mut exact = case_after.clone();
        reconcile_baseline_spellings_with(
            &mut exact,
            &case_after,
            |_, _| panic!("unchanged exact filenames must not need identity I/O"),
            |_, _| panic!("unchanged exact directories must not need identity I/O"),
        )
        .unwrap();
        assert_eq!(exact, case_after);
    }

    #[test]
    fn baseline_spelling_reconciliation_retries_partial_rename_download() {
        use std::io::Write;
        const SET: &str = "0123456789abcdef0123456789abcdef";
        const OLD: &str = "Docs/note.txt";
        const NEW: &str = "docs/note.txt";
        let owned = tempfile::tempdir().unwrap();
        let root_path = owned.path().join("root");
        let state_path = owned.path().join("state");
        std::fs::create_dir_all(root_path.join("Docs")).unwrap();
        std::fs::create_dir(&state_path).unwrap();
        std::fs::write(root_path.join(OLD), b"original").unwrap();
        let root = storage::directory(&root_path, false).unwrap();
        let state = storage::directory(&state_path, false).unwrap();
        let saved = Manifest {
            entries: BTreeMap::from([(OLD.into(), valid_entry(b"original", 1, "a"))]),
        };
        let mut progress = applied::Progress::open(&state, SET, &root, &saved).unwrap();
        progress.recover(&root).unwrap();

        // A user deletes the old directory while an ordinary remote case
        // rename is waiting. Record that deletion before downloading the new
        // path, exactly as the sync loop does.
        std::fs::remove_file(root_path.join(OLD)).unwrap();
        std::fs::remove_dir(root_path.join("Docs")).unwrap();
        let raw = scan_directory(&root, "b").unwrap();
        assert!(raw.entries.is_empty());
        let mut local = raw.clone();
        preserve_unchanged_metadata(&mut local, &saved).unwrap();
        progress.observe(&mut local, &raw, &saved, "b", 10).unwrap();
        let observed_deletion = local.entries[OLD].clone();
        assert!(observed_deletion.deleted);
        assert_eq!(observed_deletion.modified_ms, 10);
        let mut remote_deletion = observed_deletion.clone();
        remote_deletion.modified_ms = 20;
        remote_deletion.origin = "a".into();
        let downloaded = valid_entry(b"remote renamed bytes", 2, "a");
        let remote = Manifest {
            entries: BTreeMap::from([
                (OLD.into(), remote_deletion),
                (NEW.into(), downloaded.clone()),
            ]),
        };
        let (first_merged, actions, _) = merge_manifests(&saved, &local, &remote, "b", 30);
        assert_eq!(
            actions,
            [Action::Download(
                NEW.into(),
                downloaded.content_hash.clone()
            )]
        );
        assert_eq!(first_merged, remote);

        // Reuse the existing recorded-download publication order. Interrupt
        // after its durable commit, before finish and the baseline save.
        {
            let (parent, name) = storage::parent(&root, NEW, true).unwrap();
            let mut stage = storage::Temporary::new(&parent).unwrap();
            stage
                .file
                .as_mut()
                .unwrap()
                .write_all(b"remote renamed bytes")
                .unwrap();
            let publication = stage.file.as_ref().unwrap().metadata().unwrap();
            progress
                .begin(&root, NEW, NEW, None, &downloaded, Some(publication))
                .unwrap();
            stage.publish(&name).unwrap();
            progress.commit().unwrap();
        }
        drop(progress);
        let mut progress = applied::Progress::open(&state, SET, &root, &saved).unwrap();
        progress.recover(&root).unwrap();
        let overlay = progress.overlay(&saved);
        assert!(!overlay.entries[OLD].deleted);
        assert!(!overlay.entries[NEW].deleted);
        assert!(validate_manifest(&overlay).is_err());

        let mut raw = scan_directory(&root, "b").unwrap();
        assert_eq!(
            raw.entries.keys().map(String::as_str).collect::<Vec<_>>(),
            [NEW]
        );
        let scanned_before = raw.clone();
        reconcile_baseline_spellings(&root, &mut raw, &overlay).unwrap();
        assert_eq!(raw, scanned_before);
        let mut local = raw.clone();
        preserve_unchanged_metadata(&mut local, &overlay).unwrap();
        progress
            .observe(&mut local, &raw, &overlay, "b", 40)
            .unwrap();
        assert_eq!(local.entries[OLD], observed_deletion);
        assert_eq!(local.entries[NEW], downloaded);
        let (finished, actions, _) = merge_manifests(&overlay, &local, &remote, "b", 40);
        assert_eq!(finished, remote);
        assert!(actions.is_empty());
        assert!(outgoing_records(&finished, &remote).unwrap().is_empty());
        assert_eq!(
            std::fs::read(root_path.join(NEW)).unwrap(),
            b"remote renamed bytes"
        );

        progress.finish(&finished).unwrap();
        storage::atomic_write(
            &state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&finished).unwrap(),
        )
        .unwrap();
        progress.clear().unwrap();
        drop(progress);
        let saved: Manifest = serde_json::from_slice(
            &storage::read_optional(&state, &format!("{SET}.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let mut progress = applied::Progress::open(&state, SET, &root, &saved).unwrap();
        progress.recover(&root).unwrap();
        let mut raw = scan_directory(&root, "b").unwrap();
        reconcile_baseline_spellings(&root, &mut raw, &saved).unwrap();
        let mut local = raw.clone();
        preserve_unchanged_metadata(&mut local, &saved).unwrap();
        progress.observe(&mut local, &raw, &saved, "b", 50).unwrap();
        let (reopened, actions, _) = merge_manifests(&saved, &local, &remote, "b", 50);
        assert_eq!(reopened, saved);
        assert!(actions.is_empty());
        assert_eq!(
            std::fs::read(root_path.join(NEW)).unwrap(),
            b"remote renamed bytes"
        );
    }

    #[test]
    fn baseline_spelling_reconciliation_keeps_new_descendants_consistent() {
        // Model directory lookup on a normalizing filesystem. These literal
        // observations are not HFS+ runtime coverage.
        let baseline = Manifest {
            entries: BTreeMap::from([
                ("Café/a".into(), valid_entry(b"original", 1, "a")),
                ("Café/already".into(), valid_entry(b"kept", 1, "a")),
            ]),
        };
        let raw = Manifest {
            entries: BTreeMap::from([
                ("Cafe\u{301}/a".into(), valid_entry(b"original", 8, "b")),
                ("Cafe\u{301}/already".into(), valid_entry(b"kept", 8, "b")),
                ("Cafe\u{301}/b".into(), valid_entry(b"new sibling", 8, "b")),
                (
                    "Cafe\u{301}/nested/c".into(),
                    valid_entry(b"new nested child", 8, "b"),
                ),
            ]),
        };
        let mut projected = raw.clone();
        let mut opened = Vec::new();
        reconcile_baseline_spellings_with(
            &mut projected,
            &baseline,
            |_, _| panic!("unchanged filenames need only the shared directory proof"),
            |actual, requested| {
                match (actual, requested) {
                    ("Cafe\u{301}", "Café") | ("Cafe\u{301}/nested", "Café/nested") => {}
                    _ => panic!("unexpected directory projection: {actual} -> {requested}"),
                }
                opened.push(actual.to_owned());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(opened, ["Cafe\u{301}", "Cafe\u{301}/nested"]);
        assert_eq!(
            projected
                .entries
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Café/a", "Café/already", "Café/b", "Café/nested/c"]
        );
        validate_manifest(&projected).unwrap();
        assert_eq!(projected.entries["Café/b"], raw.entries["Cafe\u{301}/b"]);
        assert_eq!(
            projected.entries["Café/nested/c"],
            raw.entries["Cafe\u{301}/nested/c"]
        );
        let mut local = projected.clone();
        preserve_unchanged_metadata(&mut local, &baseline).unwrap();
        let (merged, actions, conflicts) = merge_manifests(&baseline, &local, &baseline, "b", 10);
        assert_eq!(
            actions,
            [
                Action::Upload("Café/b".into()),
                Action::Upload("Café/nested/c".into())
            ]
        );
        assert_eq!(conflicts, 0);
        validate_manifest(&merged).unwrap();
        assert_eq!(merged.entries["Café/a"], baseline.entries["Café/a"]);
        assert_eq!(outgoing_records(&merged, &baseline).unwrap().len(), 2);

        // Projection is a fixed point even for new descendants. Edited content
        // still uploads at its coherent chosen path.
        let projected_before = projected.clone();
        reconcile_baseline_spellings_with(
            &mut projected,
            &baseline,
            |_, _| panic!("the projected filenames are already exact"),
            |_, _| panic!("the projected parents are already exact"),
        )
        .unwrap();
        assert_eq!(projected, projected_before);
        local
            .entries
            .insert("Café/a".into(), valid_entry(b"edited", 12, "b"));
        let (edited, actions, _) = merge_manifests(&baseline, &local, &baseline, "b", 13);
        assert_eq!(
            actions,
            [
                Action::Upload("Café/a".into()),
                Action::Upload("Café/b".into()),
                Action::Upload("Café/nested/c".into()),
            ]
        );
        assert_eq!(edited.entries["Café/a"].content_hash, digest(b"edited"));
        validate_manifest(&edited).unwrap();

        // A normalization-distinct parent lookup is still an ordinary real
        // directory rename. Descendants keep the same raw spelling together.
        let mut renamed = raw.clone();
        let mut requested_parents = Vec::new();
        reconcile_baseline_spellings_with(
            &mut renamed,
            &baseline,
            |_, _| panic!("a missing parent alias blocks filename overrides"),
            |actual, requested| {
                assert_eq!((actual, requested), ("Cafe\u{301}", "Café"));
                requested_parents.push(actual.to_owned());
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(requested_parents, ["Cafe\u{301}"]);
        assert_eq!(renamed, raw);
        let (renamed_merged, actions, _) = merge_manifests(&baseline, &renamed, &baseline, "b", 14);
        assert!(actions.contains(&Action::DeleteRemote("Café/a".into())));
        assert!(actions.contains(&Action::Upload("Cafe\u{301}/a".into())));
        validate_manifest(&renamed_merged).unwrap();

        // An ambiguous ancestor blocks a uniquely indexed deeper spelling as
        // well as full-file overrides. No descendant may choose the other
        // ancestor spelling behind the shared parent plan.
        let ambiguous = Manifest {
            entries: BTreeMap::from([
                ("Café/a".into(), valid_entry(b"a", 1, "a")),
                ("Cafe\u{301}/résumé/b".into(), valid_entry(b"b", 1, "a")),
            ]),
        };
        let mut descendants = Manifest {
            entries: BTreeMap::from([
                ("Cafe\u{301}/a".into(), valid_entry(b"a", 2, "b")),
                (
                    "Cafe\u{301}/re\u{301}sume\u{301}/b".into(),
                    valid_entry(b"b", 2, "b"),
                ),
            ]),
        };
        let unchanged = descendants.clone();
        reconcile_baseline_spellings_with(
            &mut descendants,
            &ambiguous,
            |_, _| panic!("ambiguous ancestor must block file overrides"),
            |_, _| panic!("ambiguous ancestor must block deeper directory overrides"),
        )
        .unwrap();
        assert_eq!(descendants, unchanged);
        validate_manifest(&descendants).unwrap();

        // A proven root alias can precede an ambiguous middle directory.
        // Preserve that middle spelling and block deeper overrides, while
        // still sharing the chosen root consistently with every descendant.
        let middle_baseline = Manifest {
            entries: BTreeMap::from([
                ("Café/Depté/a".into(), valid_entry(b"a", 1, "a")),
                (
                    "Café/Depte\u{301}/résumé/b".into(),
                    valid_entry(b"b", 1, "a"),
                ),
            ]),
        };
        let mut middle = Manifest {
            entries: BTreeMap::from([
                (
                    "Cafe\u{301}/Depte\u{301}/a".into(),
                    valid_entry(b"a", 2, "b"),
                ),
                (
                    "Cafe\u{301}/Depte\u{301}/re\u{301}sume\u{301}/b".into(),
                    valid_entry(b"b", 2, "b"),
                ),
            ]),
        };
        let mut middle_opened = Vec::new();
        reconcile_baseline_spellings_with(
            &mut middle,
            &middle_baseline,
            |_, _| panic!("the ambiguous middle must block file overrides"),
            |actual, requested| {
                match (actual, requested) {
                    ("Cafe\u{301}", "Café")
                    | ("Cafe\u{301}/Depte\u{301}", "Café/Depte\u{301}")
                    | (
                        "Cafe\u{301}/Depte\u{301}/re\u{301}sume\u{301}",
                        "Café/Depte\u{301}/re\u{301}sume\u{301}",
                    ) => {}
                    _ => panic!("only the proven root may change: {actual} -> {requested}"),
                }
                middle_opened.push(actual.to_owned());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            middle_opened,
            [
                "Cafe\u{301}",
                "Cafe\u{301}/Depte\u{301}",
                "Cafe\u{301}/Depte\u{301}/re\u{301}sume\u{301}",
            ]
        );
        assert_eq!(
            middle
                .entries
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "Café/Depte\u{301}/a",
                "Café/Depte\u{301}/re\u{301}sume\u{301}/b"
            ]
        );
        assert_eq!(
            middle.entries["Café/Depte\u{301}/a"].content_hash,
            digest(b"a")
        );
        assert_eq!(
            middle.entries["Café/Depte\u{301}/re\u{301}sume\u{301}/b"].content_hash,
            digest(b"b")
        );
        validate_manifest(&middle).unwrap();

        // Final filename aliases still require their own file identity proof
        // under the already chosen parent, independent of directory aliases.
        let leaf_base = Manifest {
            entries: BTreeMap::from([("Docs/résumé.txt".into(), valid_entry(b"leaf", 1, "a"))]),
        };
        let leaf_raw = Manifest {
            entries: BTreeMap::from([(
                "Docs/re\u{301}sume\u{301}.txt".into(),
                valid_entry(b"edited leaf", 2, "b"),
            )]),
        };
        for resolves_same in [false, true] {
            let mut leaf = leaf_raw.clone();
            reconcile_baseline_spellings_with(
                &mut leaf,
                &leaf_base,
                |actual, requested| {
                    assert_eq!(
                        (actual, requested),
                        ("Docs/re\u{301}sume\u{301}.txt", "Docs/résumé.txt")
                    );
                    Ok(resolves_same)
                },
                |_, _| panic!("the exact parent needs no identity probe"),
            )
            .unwrap();
            if resolves_same {
                assert_eq!(
                    leaf.entries.keys().map(String::as_str).collect::<Vec<_>>(),
                    ["Docs/résumé.txt"]
                );
                assert_eq!(
                    leaf.entries["Docs/résumé.txt"].content_hash,
                    digest(b"edited leaf")
                );
            } else {
                assert_eq!(leaf, leaf_raw);
            }
        }
    }

    #[test]
    fn stale_remote_revisions_cannot_undo_an_accepted_baseline() {
        fn state(value: Option<&ManifestEntry>) -> Manifest {
            Manifest {
                entries: value
                    .map(|value| BTreeMap::from([("note.txt".into(), value.clone())]))
                    .unwrap_or_default(),
            }
        }
        fn deleted(mut value: ManifestEntry) -> ManifestEntry {
            value.content_hash.clear();
            value.size = 0;
            value.deleted = true;
            value.chunks = 0;
            value.object_key = None;
            value
        }
        let accepted = entry(&"b".repeat(64), 20, "b");
        let stale = entry(&"a".repeat(64), 10, "a");
        for saved in [accepted.clone(), deleted(accepted.clone())] {
            let base = state(Some(&saved));
            let local = state((!saved.deleted).then_some(&saved));
            for old_remote in [stale.clone(), deleted(stale.clone())] {
                let remote = state(Some(&old_remote));
                for manifest in [&base, &local, &remote] {
                    validate_manifest(manifest).unwrap();
                }
                let (merged, actions, conflicts) = merge_manifests(&base, &local, &remote, "b", 30);
                assert_eq!(merged, base);
                assert_eq!(conflicts, 0);
                assert_eq!(
                    actions,
                    vec![if saved.deleted {
                        Action::DeleteRemote("note.txt".into())
                    } else {
                        Action::Upload("note.txt".into())
                    }]
                );
                let records = outgoing_records(&merged, &remote).unwrap();
                assert_eq!(records.len(), 1);
                let repaired: EntryRecord = serde_json::from_slice(&records[0]).unwrap();
                assert_eq!(repaired.path, "note.txt");
                assert_eq!(repaired.entry, saved);
            }
            let (merged, actions, conflicts) = merge_manifests(&base, &local, &base, "b", 30);
            assert_eq!(merged, base);
            assert!(actions.is_empty());
            assert_eq!(conflicts, 0);
        }

        let base = state(Some(&accepted));
        // Writer and hash tie breaks remain part of the existing total order.
        for (remote_entry, advances) in [
            (entry(&"c".repeat(64), 20, "a"), false),
            (entry(&"a".repeat(64), 20, "c"), true),
            (entry(&"a".repeat(64), 20, "b"), false),
            (entry(&"c".repeat(64), 20, "b"), true),
            (entry(&"a".repeat(64), 21, "a"), true),
        ] {
            let remote = state(Some(&remote_entry));
            validate_manifest(&remote).unwrap();
            let (merged, actions, conflicts) = merge_manifests(&base, &base, &remote, "b", 30);
            assert_eq!(conflicts, 0);
            if advances {
                assert_eq!(merged, remote);
                assert_eq!(
                    actions,
                    vec![Action::Download(
                        "note.txt".into(),
                        remote_entry.content_hash
                    )]
                );
            } else {
                assert_eq!(merged, base);
                assert_eq!(actions, vec![Action::Upload("note.txt".into())]);
            }
        }
        let newer_delete = state(Some(&deleted(entry(&"a".repeat(64), 21, "a"))));
        let (merged, actions, conflicts) = merge_manifests(&base, &base, &newer_delete, "b", 30);
        assert_eq!(merged, newer_delete);
        assert_eq!(actions, vec![Action::DeleteLocal("note.txt".into())]);
        assert_eq!(conflicts, 0);

        let edited = entry(&"c".repeat(64), 22, "b");
        for (remote_entry, winner, conflicts) in [
            (stale, edited.clone(), 0),
            (entry(&"a".repeat(64), 21, "c"), edited.clone(), 1),
            (
                entry(&"a".repeat(64), 23, "a"),
                entry(&"a".repeat(64), 23, "a"),
                1,
            ),
        ] {
            let remote = state(Some(&remote_entry));
            let (merged, actions, actual_conflicts) =
                merge_manifests(&base, &state(Some(&edited)), &remote, "b", 30);
            assert_eq!(merged, state(Some(&winner)));
            assert_eq!(actual_conflicts, conflicts);
            assert_eq!(
                actions,
                vec![if winner == edited {
                    Action::Upload("note.txt".into())
                } else {
                    Action::Download("note.txt".into(), winner.content_hash)
                }]
            );
        }
    }

    #[test]
    fn newer_remote_conflict_downloads() {
        let base = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("base", 1, "a"))]),
        };
        let local = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("local", 2, "a"))]),
        };
        let remote = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("remote", 3, "b"))]),
        };
        let (merged, actions, conflicts) = merge_manifests(&base, &local, &remote, "a", 4);
        assert_eq!(conflicts, 1);
        assert_eq!(merged.entries["note.txt"].content_hash, "remote");
        assert_eq!(
            actions,
            vec![Action::Download("note.txt".into(), "remote".into())]
        );
    }

    #[test]
    fn metadata_only_change_verifies_without_replacing_identical_bytes() {
        let bytes = vec![7u8; CHUNK_SIZE + 1];
        let mut old = valid_entry(&bytes, 1, "a");
        old.object_key = None;
        old.chunks = 1;
        let state = Manifest {
            entries: BTreeMap::from([("note.txt".into(), old)]),
        };
        let new = valid_entry(&bytes, 2, "b");
        let remote = Manifest {
            entries: BTreeMap::from([("note.txt".into(), new.clone())]),
        };
        let (merged, actions, _) = merge_manifests(&state, &state, &remote, "a", 3);
        assert_eq!(merged, remote);
        assert_eq!(actions, vec![Action::VerifyLocal("note.txt".into())]);
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("note.txt"), &bytes).unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        assert!(
            FileVerification::default()
                .verify_current(&root, "note.txt", Some(&new))
                .is_ok()
        );
        std::fs::write(
            folder.path().join("note.txt"),
            b"edited during network wait",
        )
        .unwrap();
        assert!(
            FileVerification::default()
                .verify_current(&root, "note.txt", Some(&new))
                .is_err()
        );

        let config = tempfile::tempdir().unwrap();
        let state_dir = storage::directory(config.path(), false).unwrap();
        let set_id = "e".repeat(32);
        let empty = Manifest::default();
        let mut progress = applied::Progress::open(&state_dir, &set_id, &root, &empty).unwrap();
        let raw = Manifest {
            entries: BTreeMap::from([("note.txt".into(), valid_entry(&bytes, 40, "a"))]),
        };
        let eligible = first_observation_paths(&empty, &raw, &progress);
        assert_eq!(eligible, BTreeSet::from(["note.txt".into()]));
        assert!(first_observation_paths(&remote, &raw, &progress).is_empty());
        let mut local = raw.clone();
        let checks = adopt_first_remote_metadata(&mut local, &remote, &eligible);
        let (merged, actions, conflicts) = merge_manifests(&empty, &local, &remote, "a", 50);
        assert_eq!(local, remote);
        assert_eq!(merged, remote);
        assert!(actions.is_empty());
        assert_eq!(conflicts, 0);
        assert!(outgoing_records(&merged, &remote).unwrap().is_empty());
        assert_eq!(checks, vec![Action::VerifyLocal("note.txt".into())]);

        let mut wrong_size = new.clone();
        wrong_size.size += 1;
        let tombstone = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 2,
            deleted: true,
            origin: "b".into(),
            chunks: 0,
            object_key: None,
        };
        for different in [
            valid_entry(&vec![8; bytes.len()], 2, "b"),
            wrong_size,
            tombstone,
        ] {
            let different_remote = Manifest {
                entries: BTreeMap::from([("note.txt".into(), different)]),
            };
            let mut unchanged = raw.clone();
            assert!(
                adopt_first_remote_metadata(&mut unchanged, &different_remote, &eligible)
                    .is_empty()
            );
            assert_eq!(unchanged, raw);
        }

        // A failed attempt's observed edit remains causal after reopen, even
        // when the user returns to bytes that happen to match the old remote.
        let edited = Manifest {
            entries: BTreeMap::from([("note.txt".into(), valid_entry(b"observed edit", 50, "a"))]),
        };
        let mut local = edited.clone();
        progress
            .observe(&mut local, &edited, &empty, "a", 50)
            .unwrap();
        drop(progress);
        let mut progress = applied::Progress::open(&state_dir, &set_id, &root, &empty).unwrap();
        let returned = Manifest {
            entries: BTreeMap::from([("note.txt".into(), valid_entry(&bytes, 1, "a"))]),
        };
        let eligible = first_observation_paths(&empty, &returned, &progress);
        assert!(eligible.is_empty());
        let mut local = returned.clone();
        progress
            .observe(&mut local, &returned, &empty, "a", 60)
            .unwrap();
        let observed = local.clone();
        assert!(adopt_first_remote_metadata(&mut local, &remote, &eligible).is_empty());
        assert_eq!(local, observed);
        assert_eq!(local.entries["note.txt"].modified_ms, 51);
        let (merged, actions, conflicts) = merge_manifests(&empty, &local, &remote, "a", 60);
        assert_eq!(merged, local);
        assert_eq!(conflicts, 1);
        assert_eq!(actions, vec![Action::Upload("note.txt".into())]);
        assert_eq!(outgoing_records(&merged, &remote).unwrap().len(), 1);
    }

    #[test]
    fn local_deletion_produces_remote_tombstone() {
        let base = Manifest {
            entries: BTreeMap::from([("old.txt".into(), entry("old", 1, "a"))]),
        };
        let (merged, actions, _) = merge_manifests(&base, &Manifest::default(), &base, "a", 9);
        assert!(merged.entries["old.txt"].deleted);
        assert_eq!(actions, vec![Action::DeleteRemote("old.txt".into())]);
    }

    #[test]
    fn deletion_tombstones_survive_later_reconciliation() {
        let tombstone = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 9,
            deleted: true,
            origin: "a".into(),
            chunks: 0,
            object_key: None,
        };
        let state = Manifest {
            entries: BTreeMap::from([("old.txt".into(), tombstone.clone())]),
        };
        let (merged, actions, _) = merge_manifests(&state, &Manifest::default(), &state, "a", 10);
        assert_eq!(merged.entries["old.txt"], tombstone);
        assert!(actions.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "one R94_IMPL and fixture per fresh process"]
    fn outgoing_records_workload() {
        use std::hint::black_box;
        use std::time::Instant;

        // Frozen 623abe6c implementation; only the function name is changed.
        fn frozen_outgoing_records(merged: &Manifest, remote: &Manifest) -> Result<Vec<Vec<u8>>> {
            let mut changed = merged
                .entries
                .iter()
                .filter(|(path, entry)| remote.entries.get(*path) != Some(*entry))
                .collect::<Vec<_>>();
            // Publish old-spelling tombstones before a case-only replacement. Every
            // completed log prefix then remains valid if publication is interrupted.
            changed.sort_by_key(|(_, entry)| !entry.deleted);
            changed
                .into_iter()
                .map(|(path, entry)| {
                    let record = serde_json::to_vec(&EntryRecord {
                        path: path.clone(),
                        entry: entry.clone(),
                    })?;
                    if record.len() > MAX_ENTRY_RECORD_BYTES {
                        return Err(Error::Centeral("manifest entry record is too large".into()));
                    }
                    Ok(record)
                })
                .collect()
        }

        fn cpu_ticks() -> (u64, u64) {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let mut fields = stat.rsplit_once(") ").unwrap().1.split_whitespace();
            // The suffix starts at field 3. utime and stime are fields 14 and 15.
            let user = fields.nth(11).unwrap().parse().unwrap();
            let system = fields.next().unwrap().parse().unwrap();
            (user, system)
        }

        fn memory_kib() -> (u64, u64) {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let kib = |key: &str| {
                let value = status
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap();
                value.split_whitespace().next().unwrap().parse().unwrap()
            };
            (kib("VmHWM:"), kib("VmRSS:"))
        }

        let selection = std::env::var("R94_IMPL").expect("set R94_IMPL");
        let encode: fn(&Manifest, &Manifest) -> Result<Vec<Vec<u8>>> = match selection.as_str() {
            "legacy" => frozen_outgoing_records,
            "candidate" => outgoing_records,
            _ => panic!("R94_IMPL must be legacy or candidate"),
        };
        let count: usize = std::env::var("R94_ENTRIES")
            .expect("set R94_ENTRIES")
            .parse()
            .unwrap();
        assert!(matches!(count, 32_000 | 128_000));
        let repeats: usize = std::env::var("R94_REPEATS")
            .expect("set R94_REPEATS")
            .parse()
            .unwrap();
        assert!(repeats > 0);
        let case = std::env::var("R94_CASE").expect("set R94_CASE");
        let (expected_count, expected_tombstones, expected_live) = match (case.as_str(), count) {
            ("unchanged", _) => (0, 0, 0),
            ("sparse", 32_000) => (320, 160, 160),
            ("sparse", 128_000) => (1280, 640, 640),
            ("all-changed", _) => (count, count / 2, count / 2),
            _ => panic!("R94_CASE must be unchanged, sparse or all-changed"),
        };

        let keyed = valid_entry(b"x", 1, "a");
        let live = ManifestEntry {
            object_key: None,
            ..keyed.clone()
        };
        let tombstone = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 1,
            deleted: true,
            origin: "a".into(),
            chunks: 0,
            object_key: None,
        };
        let row = |index: usize, merged: bool| {
            let changed_ordinal = match case.as_str() {
                "sparse" if index.is_multiple_of(100) => Some(index / 100),
                "all-changed" => Some(index),
                _ => None,
            };
            // Delete even-numbered changes and restore odd-numbered changes.
            let ordinal = changed_ordinal.unwrap_or(index);
            let remote_deleted = ordinal % 2 == 1;
            let updated = merged && changed_ordinal.is_some();
            let deleted = if updated {
                !remote_deleted
            } else {
                remote_deleted
            };
            let mut entry = if deleted {
                tombstone.clone()
            } else if (ordinal / 2).is_multiple_of(16) {
                keyed.clone()
            } else {
                live.clone()
            };
            entry.modified_ms = index as u64 + 1 + u64::from(updated);
            (format!("f{index:06}"), entry)
        };
        let build = |merged| Manifest {
            entries: (0..count).map(|index| row(index, merged)).collect(),
        };
        let merged = build(true);
        let remote = build(false);
        validate_manifest(&merged).unwrap();
        validate_manifest(&remote).unwrap();

        let call = || {
            let records = black_box(encode(black_box(&merged), black_box(&remote)).unwrap());
            assert_eq!(records.len(), expected_count);
            records
        };
        for _ in 0..4 {
            drop(call());
        }
        let (before_hwm, before_rss) = memory_kib();
        let (before_user, before_sys) = cpu_ticks();
        let start = Instant::now();
        for _ in 1..repeats {
            drop(call());
        }
        let actual = call();
        let elapsed = start.elapsed();
        let (after_user, after_sys) = cpu_ticks();
        let (after_hwm, after_rss) = memory_kib();
        let user_ticks = after_user - before_user;
        let sys_ticks = after_sys - before_sys;

        // Regenerate input metadata one row at a time, outside all measurements.
        let mut changed_tombstones = 0;
        let mut changed_live = 0;
        assert_eq!(merged.entries.len(), count);
        assert_eq!(remote.entries.len(), count);
        for (index, (local, old)) in merged.entries.iter().zip(&remote.entries).enumerate() {
            let (path, entry) = row(index, true);
            assert_eq!(local, (&path, &entry));
            let (path, entry) = row(index, false);
            assert_eq!(old, (&path, &entry));
            if local.1 != old.1 {
                if local.1.deleted {
                    changed_tombstones += 1;
                } else {
                    changed_live += 1;
                }
            }
        }
        assert_eq!(changed_tombstones + changed_live, expected_count);
        assert_eq!(changed_tombstones, expected_tombstones);
        assert_eq!(changed_live, expected_live);

        // Every call uses the same immutable inputs and checks its record count.
        // Only the final measured batch receives a full ordered byte comparison.
        let expected = frozen_outgoing_records(&merged, &remote).unwrap();
        assert_eq!(actual.len(), expected.len());
        let mut output_bytes = 0usize;
        for (index, (record, reference)) in actual.into_iter().zip(expected).enumerate() {
            assert_eq!(record, reference, "record {index}");
            output_bytes += record.len();
        }
        println!(
            "impl={selection} case={case} entries={count} repeats={repeats} records={expected_count} output_bytes={output_bytes} elapsed_us={} user_ticks={user_ticks} sys_ticks={sys_ticks} cpu_ticks={} before_hwm_kib={before_hwm} before_rss_kib={before_rss} after_hwm_kib={after_hwm} after_rss_kib={after_rss}",
            elapsed.as_micros(),
            user_ticks + sys_ticks
        );
    }

    #[test]
    fn outgoing_records_match_frozen_order_and_bytes() {
        let live = entry("abc", 17, "peer\"é");
        let keyed = ManifestEntry {
            size: 42,
            chunks: 3,
            object_key: Some("abc-16".into()),
            ..live.clone()
        };
        let removed = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 23,
            deleted: true,
            origin: "old".into(),
            chunks: 0,
            object_key: None,
        };
        let merged = Manifest {
            entries: BTreeMap::from([
                ("a-old".into(), removed.clone()),
                ("é.txt".into(), live.clone()),
                ("README".into(), keyed.clone()),
                ("Z-old".into(), removed.clone()),
                ("same".into(), live.clone()),
                ("same-old".into(), removed.clone()),
            ]),
        };
        let remote = Manifest {
            entries: BTreeMap::from([
                (
                    "README".into(),
                    ManifestEntry {
                        object_key: None,
                        ..keyed
                    },
                ),
                ("a-old".into(), live.clone()),
                ("remote-only".into(), live.clone()),
                ("same".into(), live),
                ("same-old".into(), removed),
            ]),
        };

        // Wire bytes from the owned EntryRecord format, in stable deletion-first order.
        let expected = [
            r#"{"path":"Z-old","entry":{"content_hash":"","size":0,"modified_ms":23,"deleted":true,"origin":"old","chunks":0}}"#,
            r#"{"path":"a-old","entry":{"content_hash":"","size":0,"modified_ms":23,"deleted":true,"origin":"old","chunks":0}}"#,
            r#"{"path":"README","entry":{"content_hash":"abc","size":42,"modified_ms":17,"deleted":false,"origin":"peer\"é","chunks":3,"object_key":"abc-16"}}"#,
            r#"{"path":"é.txt","entry":{"content_hash":"abc","size":1,"modified_ms":17,"deleted":false,"origin":"peer\"é","chunks":1}}"#,
        ];
        let records = outgoing_records(&merged, &remote).unwrap();
        assert_eq!(
            records.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            expected.map(str::as_bytes)
        );
    }

    #[test]
    fn upload_layouts_preserve_unchanged_and_deleted_entries() {
        let hash = digest(b"content");
        let old = ManifestEntry {
            content_hash: hash.clone(),
            size: FILE_CHUNK_SIZE as u64 + 1,
            modified_ms: 1,
            deleted: false,
            origin: "beef".into(),
            chunks: (FILE_CHUNK_SIZE / CHUNK_SIZE + 1) as u32,
            object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
        };
        let removed = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 2,
            deleted: true,
            origin: "beef".into(),
            chunks: 0,
            object_key: None,
        };
        let mut selected = old.clone();
        selected.modified_ms = 2;
        let current = ManifestEntry {
            chunks: 2,
            object_key: Some(format!("{hash}-{FILE_CHUNK_SIZE}")),
            ..selected.clone()
        };
        let remote = Manifest {
            entries: ["a-unchanged", "b-updated", "d-deleted", "e-current"]
                .map(|path| (path.into(), old.clone()))
                .into(),
        };
        let mut merged = Manifest {
            entries: BTreeMap::from([
                ("a-unchanged".into(), old.clone()),
                ("b-updated".into(), selected.clone()),
                ("c-new".into(), selected),
                ("d-deleted".into(), removed.clone()),
                ("e-current".into(), current.clone()),
            ]),
        };
        apply_upload_layouts(&mut merged, &remote).unwrap();
        assert_eq!(merged.entries["a-unchanged"], old);
        assert_eq!(merged.entries["d-deleted"], removed);
        for path in ["b-updated", "c-new", "e-current"] {
            assert_eq!(merged.entries[path], current);
        }
    }

    #[test]
    fn upload_layout_error_keeps_first_failure_and_unchanged_large_entries() {
        let original = valid_entry(b"content", 1, "beef");
        let mut excessive = original.clone();
        excessive.size = u64::MAX;
        let mut merged = Manifest {
            entries: BTreeMap::from([
                ("a".into(), original.clone()),
                ("b".into(), excessive),
                ("c".into(), original.clone()),
            ]),
        };
        let unchanged = merged.clone();
        apply_upload_layouts(&mut merged, &unchanged).unwrap();
        assert_eq!(merged, unchanged);
        assert!(matches!(
            apply_upload_layouts(&mut merged, &Manifest::default()),
            Err(Error::Centeral(message)) if message == "file exceeds supported chunk count"
        ));
        let key = Some(format!("{}-{FILE_CHUNK_SIZE}", original.content_hash));
        assert_eq!(merged.entries["a"].object_key, key);
        // Preserve the original assignment-before-counting behavior on failure.
        assert_eq!(merged.entries["b"].object_key, key);
        assert_eq!(merged.entries["b"].chunks, original.chunks);
        assert_eq!(merged.entries["c"], original);
    }

    #[test]
    fn outgoing_records_ordered_diff_matches_lookup_across_map_shapes() {
        let row = |index: usize| {
            let mut value = valid_entry(b"content", index as u64 + 1, "peer-\"é");
            if index.is_multiple_of(7) {
                value.content_hash.clear();
                value.size = 0;
                value.deleted = true;
                value.chunks = 0;
                value.object_key = None;
            }
            value
        };
        for count in [0, 1, 63, 64, 65, 129, 1024] {
            for remote_count in [0, count / 2, count, count * 2, count * 2 + 1, count * 8] {
                for offset in [0, 1, count * 4] {
                    let merged = Manifest {
                        entries: (0..count)
                            .map(|index| (format!("é/雪/{:06}", index * 2), row(index)))
                            .collect(),
                    };
                    let remote = Manifest {
                        entries: (0..remote_count)
                            .map(|index| {
                                let mut value = row(index);
                                match index % 9 {
                                    0 => value.modified_ms += 1,
                                    1 => value.origin.push('b'),
                                    2 => value.content_hash.push('c'),
                                    3 => value.size += 1,
                                    4 => value.deleted = !value.deleted,
                                    5 => value.chunks += 1,
                                    6 => value.object_key = Some("different-layout".into()),
                                    _ => {}
                                }
                                (format!("é/雪/{:06}", index * 2 + offset), value)
                            })
                            .collect(),
                    };
                    // The frozen lookup rule and owned wire type are independent
                    // of the ordered cursor and the borrowed production encoder.
                    let mut expected = merged
                        .entries
                        .iter()
                        .filter(|(path, entry)| remote.entries.get(*path) != Some(*entry))
                        .collect::<Vec<_>>();
                    expected.sort_by_key(|(_, entry)| !entry.deleted);
                    let expected = expected
                        .into_iter()
                        .map(|(path, entry)| {
                            serde_json::to_vec(&EntryRecord {
                                path: path.clone(),
                                entry: entry.clone(),
                            })
                            .unwrap()
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        outgoing_records(&merged, &remote).unwrap(),
                        expected,
                        "count={count}, remote_count={remote_count}, offset={offset}",
                    );
                }
            }
        }
    }

    #[test]
    fn outgoing_records_check_serialized_size_only_for_changes() {
        for deleted in [true, false] {
            let mut record = EntryRecord {
                path: "é".into(),
                entry: ManifestEntry {
                    deleted,
                    ..entry("abc", 1, "\"")
                },
            };
            let padding = MAX_ENTRY_RECORD_BYTES - serde_json::to_vec(&record).unwrap().len();
            record.entry.origin.push_str(&"x".repeat(padding));
            let expected = serde_json::to_vec(&record).unwrap();
            assert_eq!(expected.len(), MAX_ENTRY_RECORD_BYTES);
            let mut merged = Manifest {
                entries: BTreeMap::from([(record.path.clone(), record.entry)]),
            };
            assert_eq!(
                outgoing_records(&merged, &Manifest::default()).unwrap(),
                vec![expected]
            );

            merged
                .entries
                .get_mut(&record.path)
                .unwrap()
                .origin
                .push('x');
            let mut earlier = entry("short", 2, "other");
            earlier.deleted = deleted;
            merged.entries.insert("A".into(), earlier);
            assert!(matches!(
                outgoing_records(&merged, &Manifest::default()),
                Err(Error::Centeral(message)) if message == "manifest entry record is too large"
            ));
            assert!(outgoing_records(&merged, &merged).unwrap().is_empty());
        }
    }

    #[test]
    fn case_only_rename_records_are_valid_after_every_published_prefix() {
        let original = valid_entry(b"same bytes", 1, "a");
        let base = Manifest {
            entries: BTreeMap::from([("Readme.txt".into(), original.clone())]),
        };
        let renamed = Manifest {
            entries: BTreeMap::from([("README.txt".into(), original)]),
        };
        let (merged, actions, _) = merge_manifests(&base, &renamed, &base, "a", 2);
        validate_manifest(&merged).unwrap();
        assert!(merged.entries["Readme.txt"].deleted);
        assert!(!merged.entries["README.txt"].deleted);
        assert!(actions.contains(&Action::DeleteRemote("Readme.txt".into())));
        assert!(actions.contains(&Action::Upload("README.txt".into())));
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::DeleteLocal(_)))
        );

        // Raw lexical order puts README before Readme. Publishing the tombstone
        // first keeps a receiver usable even if the writer stops after one record.
        let records = outgoing_records(&merged, &base).unwrap();
        assert_eq!(records.len(), 2);
        let first: EntryRecord = serde_json::from_slice(&records[0]).unwrap();
        assert_eq!(first.path, "Readme.txt");
        assert!(first.entry.deleted);
        let mut received = base.clone();
        for record in &records {
            apply_record(&mut received, record).unwrap();
            validate_manifest(&received).unwrap();
        }
        assert_eq!(received, merged);
        let mut replay = base;
        for record in records.iter().rev() {
            apply_record(&mut replay, record).unwrap();
        }
        assert_eq!(replay, merged);
    }

    #[test]
    fn case_alias_tombstones_never_schedule_deletion_of_an_absent_spelling() {
        let live = valid_entry(b"already renamed", 2, "b");
        let local = Manifest {
            entries: BTreeMap::from([("README.txt".into(), live.clone())]),
        };
        let mut tombstone = live.clone();
        tombstone.deleted = true;
        tombstone.modified_ms = 3;
        tombstone.content_hash.clear();
        tombstone.size = 0;
        tombstone.chunks = 0;
        tombstone.object_key = None;
        let remote = Manifest {
            entries: BTreeMap::from([
                ("Readme.txt".into(), tombstone.clone()),
                ("README.txt".into(), live),
            ]),
        };
        // Both a new attachment and a previously recorded deletion have no
        // exact local Readme spelling. On an insensitive filesystem, looking
        // it up anyway could resolve the live README file.
        for base in [
            Manifest::default(),
            Manifest {
                entries: BTreeMap::from([("Readme.txt".into(), tombstone)]),
            },
        ] {
            let (merged, actions, _) = merge_manifests(&base, &local, &remote, "b", 4);
            validate_manifest(&merged).unwrap();
            assert_eq!(merged, remote);
            assert!(actions.is_empty(), "{actions:?}");
        }
    }

    #[test]
    fn multiple_case_tombstones_allow_one_live_name_but_not_two() {
        let live = valid_entry(b"content", 1, "a");
        let mut tombstone = live.clone();
        tombstone.deleted = true;
        tombstone.content_hash.clear();
        tombstone.size = 0;
        tombstone.chunks = 0;
        tombstone.object_key = None;
        let mut manifest = Manifest {
            entries: BTreeMap::from([
                ("Readme.txt".into(), tombstone.clone()),
                ("README.txt".into(), tombstone),
                ("readme.txt".into(), live.clone()),
            ]),
        };
        validate_manifest(&manifest).unwrap();
        manifest.entries.insert("readME.txt".into(), live);
        assert!(validate_manifest(&manifest).is_err());

        // A third simultaneous live spelling is a conflict, not a rename.
        let base = Manifest::default();
        let local = Manifest {
            entries: BTreeMap::from([("ReadMe.txt".into(), valid_entry(b"local", 2, "a"))]),
        };
        let remote = Manifest {
            entries: BTreeMap::from([("README.txt".into(), valid_entry(b"remote", 3, "b"))]),
        };
        let (merged, _, _) = merge_manifests(&base, &local, &remote, "a", 4);
        assert!(validate_manifest(&merged).is_err());
    }

    #[test]
    fn case_rename_publication_preserves_a_recreated_destination() {
        let root = tempfile::tempdir().unwrap();
        case_rename_publication_preserves_a_recreated_destination_in(root.path());
    }

    fn case_rename_publication_preserves_a_recreated_destination_in(parent: &std::path::Path) {
        let folder = tempfile::tempdir_in(parent).unwrap();
        let root = storage::directory(&folder.path().canonicalize().unwrap(), false).unwrap();
        std::fs::write(folder.path().join("Readme.txt"), b"previous").unwrap();
        let expected = valid_entry(b"previous", 1, "a");
        let claim = preserve_current(&root, "Readme.txt", Some(&expected))
            .unwrap()
            .unwrap();
        std::fs::write(folder.path().join("README.txt"), b"late editor bytes").unwrap();
        let mut temporary = storage::Temporary::new(&root).unwrap();
        temporary
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote")
            .unwrap();
        assert!(temporary.publish("README.txt").is_err());
        // Restore may succeed on a sensitive filesystem or fail on an
        // insensitive alias. Neither outcome may overwrite the late writer.
        let _ = claim.restore(&root);
        assert_eq!(
            std::fs::read(folder.path().join("README.txt")).unwrap(),
            b"late editor bytes"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location)).unwrap(),
            b"previous"
        );
    }

    #[tokio::test]
    async fn two_clients_receive_case_renames_and_keep_an_already_renamed_destination() {
        let root = tempfile::tempdir().unwrap();
        exercise_case_rename_clients(root.path()).await;
    }

    // This test must be selected explicitly on a root-owned case-insensitive
    // volume, or under a Windows/Wine filesystem with case-insensitive lookup.
    // A sensitive volume is an error, never a silently skipped success.
    #[tokio::test]
    #[ignore = "requires an explicitly selected case-insensitive filesystem"]
    async fn case_insensitive_filesystem_applies_rename_history_without_clobber() {
        let configured = std::env::var_os("CENTERALSYNC_CASE_INSENSITIVE_TEST_ROOT");
        let root = match configured {
            Some(path) => tempfile::tempdir_in(path).unwrap(),
            None if cfg!(windows) => tempfile::tempdir().unwrap(),
            None => {
                panic!("set CENTERALSYNC_CASE_INSENSITIVE_TEST_ROOT to an owned insensitive volume")
            }
        };
        let canonical = root.path().canonicalize().unwrap();
        let dir = storage::directory(&canonical, false).unwrap();
        std::fs::write(canonical.join("CaseProbe"), b"owned probe").unwrap();
        let exact = storage::read_name(&dir, "CaseProbe")
            .unwrap()
            .metadata()
            .unwrap();
        let alias = storage::read_name(&dir, "cAsEpRoBe")
            .expect("selected filesystem must resolve case-insensitive aliases")
            .metadata()
            .unwrap();
        use cap_fs_ext::MetadataExt;
        assert_eq!(
            (exact.dev(), exact.ino()),
            (alias.dev(), alias.ino()),
            "mixed-case lookup must resolve the same file identity"
        );
        assert_eq!(
            dir.entries().unwrap().count(),
            1,
            "probe must have one preserved-spelling directory entry"
        );
        dir.remove_file("CaseProbe").unwrap();
        exercise_case_rename_clients(&canonical).await;
        case_rename_publication_preserves_a_recreated_destination_in(&canonical);
        exercise_directory_recases(&canonical).await;
        case_renamed_root_cannot_be_attached_twice_in(&canonical).await;
    }

    async fn case_renamed_root_cannot_be_attached_twice_in(parent: &std::path::Path) {
        let container = tempfile::tempdir_in(parent).unwrap();
        let root = container.path().canonicalize().unwrap();
        let original = root.join("Folder");
        let renamed = root.join("folder");
        let config = root.join("config");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("keep.txt"), b"owned bytes").unwrap();
        let mut engine =
            SyncEngine::open_with_endpoint(config.clone(), root.join("absent-provider")).unwrap();
        let first = engine.add_set("first", original.clone(), vec![]).unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();

        rename_fixture_case(&root, "Folder", "folder");
        // This helper runs only inside the explicitly selected insensitive test.
        // A sensitive volume must fail rather than become a skipped success.
        storage::directory(&original, false)
            .expect("old spelling must still resolve on the selected insensitive filesystem");
        let error = engine
            .add_set("second", renamed.clone(), vec![])
            .unwrap_err();
        assert!(error.to_string().contains("already attached"));
        assert_eq!(engine.sets(), std::slice::from_ref(&first));
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
        assert_eq!(
            std::fs::read(renamed.join("keep.txt")).unwrap(),
            b"owned bytes"
        );

        // Older clients could persist the second spelling under another space.
        let mut legacy = first.clone();
        legacy.id = "f".repeat(32);
        assert_ne!(legacy.id, first.id);
        legacy.local_root = renamed.clone();
        legacy.enabled = false;
        engine.config.sets.push(legacy);
        engine.persist_config().unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();
        let error = engine.sync(&first.id).await.unwrap_err();
        assert!(error.to_string().contains("already attached"));
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
        assert_eq!(
            std::fs::read(renamed.join("keep.txt")).unwrap(),
            b"owned bytes"
        );
    }

    fn rename_fixture_case(parent: &std::path::Path, old: &str, new: &str) {
        assert_ne!(old, new);
        assert!(old.eq_ignore_ascii_case(new));
        let names = || {
            std::fs::read_dir(parent)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>()
        };
        let old_name = std::ffi::OsString::from(old);
        let new_name = std::ffi::OsString::from(new);
        let before = names();
        assert!(
            before.contains(&old_name),
            "missing original spelling: {before:?}"
        );
        assert!(
            !before.contains(&new_name),
            "destination already exists: {before:?}"
        );

        // A successful direct case-only rename may leave its spelling unchanged.
        // Use an exclusively created intermediate owner to establish the fixture.
        let staging = tempfile::tempdir_in(parent).unwrap();
        let intermediate = staging.path().join("entry");
        std::fs::rename(parent.join(old), &intermediate).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(parent.join(new))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        std::fs::rename(&intermediate, parent.join(new)).unwrap();
        staging.close().unwrap();

        let after = names();
        assert!(
            after.contains(&new_name),
            "missing renamed spelling: {after:?}"
        );
        assert!(
            !after.contains(&old_name),
            "old spelling still exists: {after:?}"
        );
    }

    async fn confirm_fixture_set(engine: &mut SyncEngine, id: &str) {
        let expected = engine
            .sets()
            .iter()
            .find(|set| set.id == id)
            .unwrap()
            .clone();
        let account = client_account(&engine.connect_client().await.unwrap())
            .await
            .unwrap();
        engine.confirm_account(&expected, &account).await.unwrap();
    }

    async fn exercise_case_rename_clients(parent: &std::path::Path) {
        let provider = tempfile::tempdir_in(parent).unwrap();
        let provider_path = provider.path().canonicalize().unwrap();
        let endpoint = provider_path.join("endpoint.json");
        let service = centeral::service::CenteralService::open(provider_path.join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let first_config = tempfile::tempdir_in(parent).unwrap();
        let second_config = tempfile::tempdir_in(parent).unwrap();
        let first_folder = tempfile::tempdir_in(parent).unwrap();
        let second_folder = tempfile::tempdir_in(parent).unwrap();
        std::fs::write(first_folder.path().join("Readme.txt"), b"rename bytes").unwrap();
        let mut first = SyncEngine::open_with_endpoint(
            first_config.path().canonicalize().unwrap(),
            endpoint.clone(),
        )
        .unwrap();
        let mut second =
            SyncEngine::open_with_endpoint(second_config.path().canonicalize().unwrap(), endpoint)
                .unwrap();
        let set = first
            .add_set(
                "Rename",
                first_folder.path().canonicalize().unwrap(),
                Vec::new(),
            )
            .unwrap();
        confirm_fixture_set(&mut first, &set.id).await;
        first.sync(&set.id).await.unwrap();
        second
            .attach_set(
                set.id.clone(),
                "Rename",
                second_folder.path().canonicalize().unwrap(),
                Vec::new(),
            )
            .unwrap();
        confirm_fixture_set(&mut second, &set.id).await;
        second.sync(&set.id).await.unwrap();

        rename_fixture_case(first_folder.path(), "Readme.txt", "README.txt");
        first.sync(&set.id).await.unwrap();
        let received = second.sync(&set.id).await.unwrap();
        assert_eq!(received.deleted_local, 1);
        assert_eq!(received.downloaded, 1);
        assert_eq!(received.preserved_local.len(), 1);
        assert_eq!(
            std::fs::read(second_folder.path().join(&received.preserved_local[0])).unwrap(),
            b"rename bytes"
        );
        let second_root =
            storage::directory(&second_folder.path().canonicalize().unwrap(), false).unwrap();
        assert_eq!(
            scan_directory(&second_root, "b")
                .unwrap()
                .entries
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["README.txt".to_owned()]
        );

        // Both local folders already have the next spelling before receiving
        // the newer remote tombstone. It must not delete either live alias.
        for folder in [&first_folder, &second_folder] {
            rename_fixture_case(folder.path(), "README.txt", "readme.txt");
        }
        first.sync(&set.id).await.unwrap();
        let already_renamed = second.sync(&set.id).await.unwrap();
        assert_eq!(already_renamed.deleted_local, 0);
        assert!(already_renamed.preserved_local.is_empty());
        assert_eq!(
            std::fs::read(second_folder.path().join("readme.txt")).unwrap(),
            b"rename bytes"
        );
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert_eq!(first.sync(&set.id).await.unwrap().changed(), 0);
        assert_eq!(second.sync(&set.id).await.unwrap().changed(), 0);

        // Reuse an earlier spelling after two historical tombstones, then
        // deliver the same remote history repeatedly without deleting its alias.
        rename_fixture_case(first_folder.path(), "readme.txt", "Readme.txt");
        first.sync(&set.id).await.unwrap();
        let back = second.sync(&set.id).await.unwrap();
        assert_eq!(back.deleted_local, 1);
        assert_eq!(back.downloaded, 1);
        assert_eq!(
            std::fs::read(second_folder.path().join("Readme.txt")).unwrap(),
            b"rename bytes"
        );
        assert_eq!(
            scan_directory(&second_root, "b")
                .unwrap()
                .entries
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["Readme.txt".to_owned()]
        );
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert_eq!(first.sync(&set.id).await.unwrap().changed(), 0);
        assert_eq!(second.sync(&set.id).await.unwrap().changed(), 0);
        server_task.abort();
        let _ = server_task.await;
    }

    #[test]
    fn pending_directory_recovery_is_completed_before_disable_or_remove() {
        for remove in [false, true] {
            let config = tempfile::tempdir().unwrap();
            let folder = tempfile::tempdir().unwrap();
            let root = folder.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join("Docs/.centeralsync-preserved-existing")).unwrap();
            std::fs::write(
                root.join("Docs/.centeralsync-preserved-existing/old"),
                b"retained",
            )
            .unwrap();
            let mut engine = SyncEngine::open(config.path().canonicalize().unwrap()).unwrap();
            let set = engine
                .add_set("Recovery", root.clone(), Vec::new())
                .unwrap();
            engine.config.sets[0]
                .preserved_copies
                .push("Docs/.centeralsync-preserved-existing/old".into());
            engine.persist_config().unwrap();
            let root_dir = storage::directory(&root, false).unwrap();
            let state = engine.state_dir().unwrap();
            let journal_name = format!("recase-{}.json", set.id);
            let journal = recase::Journal::begin(
                &root_dir,
                &state,
                &journal_name,
                "Docs".into(),
                "docs".into(),
            )
            .unwrap();
            journal.complete(&root_dir).unwrap();
            // Simulate restart before backup listing rewrite/journal removal.
            drop(state);
            drop(root_dir);
            drop(engine);
            // A later edit can reuse the retired spelling on a case-sensitive
            // volume. The reserved temporary name is distinct on every volume.
            let old_name = root.join("Docs");
            let separate_old = !old_name.try_exists().unwrap();
            if separate_old {
                std::fs::write(&old_name, b"new file at old spelling").unwrap();
            }
            let temporary = root.join(&journal.temporary);
            if remove {
                std::fs::write(&temporary, b"later temporary occupant").unwrap();
            }
            let mut reopened = SyncEngine::open(config.path().canonicalize().unwrap()).unwrap();
            if remove {
                reopened.remove_set(&set.id).unwrap();
            } else {
                reopened.set_enabled(&set.id, false).unwrap();
            }
            assert_eq!(
                std::fs::read(root.join("docs/.centeralsync-preserved-existing/old")).unwrap(),
                b"retained"
            );
            if separate_old {
                assert_eq!(
                    std::fs::read(old_name).unwrap(),
                    b"new file at old spelling"
                );
            }
            if remove {
                assert_eq!(
                    std::fs::read(temporary).unwrap(),
                    b"later temporary occupant"
                );
            }
            assert!(
                recase::Journal::load(&reopened.state_dir().unwrap(), &journal_name)
                    .unwrap()
                    .is_none()
            );
            let saved = SyncEngine::open(config.path().canonicalize().unwrap()).unwrap();
            if remove {
                assert!(saved.sets().is_empty());
            } else {
                assert!(!saved.sets()[0].enabled);
                assert_eq!(
                    saved.sets()[0].preserved_copies,
                    ["docs/.centeralsync-preserved-existing/old"]
                );
            }
        }
    }

    #[test]
    fn pending_file_detach_preserves_ambiguous_recovery_and_allows_completed_retry() {
        for boundary in ["before_claim", "after_claim", "after_publication"] {
            let config = tempfile::tempdir().unwrap();
            let folder = tempfile::tempdir().unwrap();
            let config_path = config.path().canonicalize().unwrap();
            let folder_path = folder.path().canonicalize().unwrap();
            let mut engine = SyncEngine::open(config_path.clone()).unwrap();
            let set = engine
                .add_set("Recovery", folder_path.clone(), Vec::new())
                .unwrap();
            let root = storage::directory(&folder_path, false).unwrap();
            root.write("note.txt", b"original").unwrap();
            root.write("keep.txt", b"sentinel").unwrap();
            let identity = |path: &str| {
                let metadata = root.symlink_metadata(path).unwrap();
                (metadata.dev(), metadata.ino())
            };
            let original_identity = identity("note.txt");
            let sentinel_identity = identity("keep.txt");
            let baseline = scan_directory(&root, &engine.config.device_id).unwrap();
            engine.save_manifest(&set.id, &baseline).unwrap();
            let state = engine.state_dir().unwrap();
            let manifest_name = format!("{}.json", set.id);
            let journal_name = format!("applied-{}.json", set.id);
            let manifest_bytes = state.read(&manifest_name).unwrap();
            let incoming = valid_entry(b"incoming", 20, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
            let mut temporary = storage::Temporary::new(&root).unwrap();
            temporary
                .file
                .as_mut()
                .unwrap()
                .write_all(b"incoming")
                .unwrap();
            let mut temporary = temporary.prepare_publication().unwrap();
            let metadata = temporary.metadata().unwrap();
            let incoming_identity = (metadata.dev(), metadata.ino());
            let mut progress = applied::Progress::open(&state, &set.id, &root, &baseline).unwrap();
            progress
                .begin(
                    &root,
                    "note.txt",
                    "note.txt",
                    baseline.entries.get("note.txt"),
                    &incoming,
                    Some(metadata),
                )
                .unwrap();
            let preserved = if boundary == "before_claim" {
                None
            } else {
                Some(
                    FileVerification::default()
                        .prepare_target_with(
                            &root,
                            "note.txt",
                            baseline.entries.get("note.txt"),
                            |claim| progress.backup(claim),
                        )
                        .unwrap()
                        .unwrap()
                        .location,
                )
            };
            if boundary == "after_publication" {
                temporary.publish("note.txt").unwrap();
            }
            // Model restart at an actual durable boundary without killing a process.
            let staging_name = temporary.retain();
            let journal_before =
                applied::decoded_journal_for_test(&state.read(&journal_name).unwrap()).unwrap();
            drop(progress);
            drop(engine);
            let mut reopened = SyncEngine::open(config_path.clone()).unwrap();
            assert!(applied::has_pending(&state, &set.id).unwrap());
            assert!(reopened.sets()[0].preserved_copies.is_empty());
            if boundary == "after_claim" {
                let error = reopened.remove_set(&set.id).unwrap_err();
                let Error::Preserved { message, location } = error else {
                    panic!("ambiguous replacement must retain its recovery authority: {error}");
                };
                assert!(message.contains("interrupted sync result"));
                assert_eq!(Some(&location), preserved.as_ref());
                assert!(!folder_path.join("note.txt").exists());
                assert_eq!(state.read(&manifest_name).unwrap(), manifest_bytes);
                assert_eq!(
                    applied::decoded_journal_for_test(&state.read(&journal_name).unwrap()).unwrap(),
                    journal_before
                );
                assert!(applied::has_pending(&state, &set.id).unwrap());
                drop(reopened);
                let saved = SyncEngine::open(config_path.clone()).unwrap();
                let mut expected = set.clone();
                expected.preserved_copies.push(location);
                assert_eq!(saved.sets(), &[expected]);
                drop(saved);
                assert_eq!(root.read(preserved.as_ref().unwrap()).unwrap(), b"original");
                assert_eq!(identity(preserved.as_ref().unwrap()), original_identity);
                assert_eq!(root.read(&staging_name).unwrap(), b"incoming");
                assert_eq!(identity(&staging_name), incoming_identity);
                assert_eq!(root.read("keep.txt").unwrap(), b"sentinel");
                assert_eq!(identity("keep.txt"), sentinel_identity);
                // Explicitly finish publication using the retained inode. A fresh
                // owner can now recognize it and detach without losing either copy.
                root.hard_link(&staging_name, &root, "note.txt").unwrap();
                reopened = SyncEngine::open(config_path.clone()).unwrap();
            }
            reopened.remove_set(&set.id).unwrap();
            drop(reopened);
            assert!(SyncEngine::open(config_path).unwrap().sets().is_empty());
            assert!(!applied::has_pending(&state, &set.id).unwrap());
            assert!(
                storage::read_optional(&state, &journal_name)
                    .unwrap()
                    .is_none()
            );
            assert!(
                storage::read_optional(&state, &manifest_name)
                    .unwrap()
                    .is_none()
            );
            let expected = if boundary == "before_claim" {
                b"original"
            } else {
                b"incoming"
            };
            assert_eq!(root.read("note.txt").unwrap(), expected);
            assert_eq!(
                identity("note.txt"),
                if boundary == "before_claim" {
                    original_identity
                } else {
                    incoming_identity
                }
            );
            if let Some(location) = preserved {
                assert_eq!(root.read(&location).unwrap(), b"original");
                assert_eq!(identity(&location), original_identity);
            }
            assert_eq!(root.read(&staging_name).unwrap(), b"incoming");
            assert_eq!(identity(&staging_name), incoming_identity);
            assert_eq!(root.read("keep.txt").unwrap(), b"sentinel");
            assert_eq!(identity("keep.txt"), sentinel_identity);
        }
    }

    #[test]
    fn missing_root_detach_without_pending_mutation_keeps_other_folders() {
        for completed_journal in [false, true] {
            let config = tempfile::tempdir().unwrap();
            let folders = tempfile::tempdir().unwrap();
            let config_path = config.path().canonicalize().unwrap();
            let missing_path = folders.path().canonicalize().unwrap().join("missing");
            let other_path = folders.path().canonicalize().unwrap().join("other");
            let mut engine = SyncEngine::open(config_path.clone()).unwrap();
            let missing = engine
                .add_set("Missing", missing_path.clone(), Vec::new())
                .unwrap();
            let other = engine
                .add_set("Other", other_path.clone(), Vec::new())
                .unwrap();
            std::fs::write(other_path.join("keep.txt"), b"unrelated").unwrap();
            let state = engine.state_dir().unwrap();
            let journal_name = format!("applied-{}.json", missing.id);
            if completed_journal {
                let root = storage::directory(&missing_path, false).unwrap();
                root.write("completed.txt", b"completed").unwrap();
                let baseline = Manifest::default();
                engine.save_manifest(&missing.id, &baseline).unwrap();
                let raw = scan_directory(&root, &engine.config.device_id).unwrap();
                let mut completed = raw.clone();
                let mut progress =
                    applied::Progress::open(&state, &missing.id, &root, &baseline).unwrap();
                progress
                    .observe(
                        &mut completed,
                        &raw,
                        &baseline,
                        &engine.config.device_id,
                        unix_millis(),
                    )
                    .unwrap();
                progress.finish(&completed).unwrap();
                engine.save_manifest(&missing.id, &completed).unwrap();
                let journal =
                    applied::decoded_journal_for_test(&state.read(&journal_name).unwrap()).unwrap();
                let finished_hash = digest(&serde_json::to_vec(&completed).unwrap());
                assert_eq!(journal["finishing"].as_str(), Some(finished_hash.as_str()));
                assert!(journal["pending"].is_null());
                root.remove_file("completed.txt").unwrap();
            }
            assert_eq!(
                storage::read_optional(&state, &journal_name)
                    .unwrap()
                    .is_some(),
                completed_journal
            );
            assert!(!applied::has_pending(&state, &missing.id).unwrap());
            std::fs::remove_dir(&missing_path).unwrap();
            drop(engine);
            let mut reopened = SyncEngine::open(config_path.clone()).unwrap();
            reopened.remove_set(&missing.id).unwrap();
            assert_eq!(SyncEngine::open(config_path).unwrap().sets(), &[other]);
            assert_eq!(
                std::fs::read(other_path.join("keep.txt")).unwrap(),
                b"unrelated"
            );
            assert!(!missing_path.exists());
            assert!(
                storage::read_optional(&state, &format!("applied-{}.json", missing.id))
                    .unwrap()
                    .is_none()
            );
        }
    }

    mod local_rebase {
        use super::*;

        fn tombstone(revision: u64) -> ManifestEntry {
            ManifestEntry {
                content_hash: String::new(),
                size: 0,
                modified_ms: revision,
                deleted: true,
                origin: "b".into(),
                chunks: 0,
                object_key: None,
            }
        }

        // The complete per-move map projection at 6ce90a80.
        fn frozen_rebase(local: &mut Manifest, old: &str, new: &str) -> Result<()> {
            for (path, entry) in std::mem::take(&mut local.entries) {
                let rewritten = if path == old {
                    new.into()
                } else {
                    path.strip_prefix(old)
                        .and_then(|suffix| suffix.strip_prefix('/'))
                        .map_or_else(|| path.to_owned(), |suffix| format!("{new}/{suffix}"))
                };
                if local.entries.insert(rewritten, entry).is_some() {
                    return Err(Error::Centeral(
                        "local paths collided after directory case change".into(),
                    ));
                }
            }
            Ok(())
        }

        #[test]
        fn complete_manifest_matches_after_each_move() {
            let mut legacy = valid_entry(b"legacy", 72, "a");
            legacy.object_key = None;
            let mut chunked = valid_entry(b"chunked", 73, "c");
            chunked.size = CHUNK_SIZE as u64 + 1;
            chunked.chunks = 2;
            let initial = Manifest {
                entries: BTreeMap::from([
                    ("Docs".into(), tombstone(8)),
                    ("Docs/Café".into(), tombstone(9)),
                    ("Docs/Café/Ω".into(), chunked),
                    ("Docs/Café/gone".into(), tombstone(i64::MAX as u64)),
                    ("Docs/Cafe\u{301}/distinct".into(), tombstone(15)),
                    ("Docs/Café-old/file".into(), legacy.clone()),
                    ("Docs/other".into(), legacy),
                    ("Docs-old/x".into(), tombstone(10)),
                    ("Docs.1".into(), tombstone(11)),
                    ("Docs0/x".into(), tombstone(12)),
                    ("DOCS/case-alias".into(), tombstone(16)),
                    ("docs/already".into(), tombstone(13)),
                    ("tail".into(), tombstone(14)),
                ]),
            };
            validate_manifest(&initial).unwrap();
            for original in [Manifest::default(), initial] {
                let mut candidate = original.clone();
                let mut baseline = original.clone();
                for (old, new) in [
                    ("Missing", "missing"),
                    ("Docs", "docs"),
                    ("docs/Café", "docs/cafe\u{301}"),
                    ("docs/cafe\u{301}", "docs/Café"),
                    ("docs", "Docs"),
                ] {
                    frozen_rebase(&mut baseline, old, new).unwrap();
                    recase::rebase_local(&mut candidate, old, new).unwrap();
                    assert_eq!(candidate, baseline, "{old} -> {new}");
                }
            }
        }

        #[test]
        fn rebases_preserve_complete_metadata_across_directory_densities() {
            for affected in [0, 1, 7, 16, 31, 32] {
                for collision in [false, true] {
                    if collision && affected == 0 {
                        continue;
                    }
                    let mut candidate = Manifest::default();
                    for index in 0..32 {
                        let parent = if index < affected {
                            "Docs/Sub"
                        } else if index % 2 == 0 {
                            "Before"
                        } else {
                            "Tail"
                        };
                        let entry = if index % 3 == 0 {
                            tombstone(index + 1)
                        } else {
                            valid_entry(b"retained bytes", index + 1, "a")
                        };
                        candidate.entries.insert(format!("{parent}/{index}"), entry);
                    }
                    if collision {
                        candidate.entries.insert("docs/Sub/0".into(), tombstone(99));
                    }
                    let mut baseline = candidate.clone();
                    for (old, new) in [("Docs", "docs"), ("docs/Sub", "docs/sub")] {
                        let expected = frozen_rebase(&mut baseline, old, new);
                        let actual = recase::rebase_local(&mut candidate, old, new);
                        assert_eq!(
                            actual.as_ref().map_err(ToString::to_string),
                            expected.as_ref().map_err(ToString::to_string)
                        );
                        if expected.is_err() {
                            break;
                        }
                        assert_eq!(candidate, baseline);
                    }
                }
            }
        }

        #[test]
        fn first_colliding_move_matches_for_exact_keys_and_descendants() {
            let live = valid_entry(b"x", 3, "a");
            let dead = tombstone(5);
            for (old, new) in [("Docs", "docs"), ("docs", "Docs")] {
                for suffix in ["", "/筆記/file"] {
                    for (left, right) in [
                        (&live, &live),
                        (&live, &dead),
                        (&dead, &live),
                        (&dead, &dead),
                    ] {
                        let mut candidate = Manifest {
                            entries: BTreeMap::from([
                                ("First/a".into(), live.clone()),
                                (format!("{old}{suffix}"), left.clone()),
                                (format!("{new}{suffix}"), right.clone()),
                            ]),
                        };
                        let mut baseline = candidate.clone();
                        frozen_rebase(&mut baseline, "First", "first").unwrap();
                        recase::rebase_local(&mut candidate, "First", "first").unwrap();
                        assert_eq!(candidate, baseline);
                        for result in [
                            frozen_rebase(&mut baseline, old, new),
                            recase::rebase_local(&mut candidate, old, new),
                        ] {
                            assert!(matches!(result, Err(Error::Centeral(message))
                                if message == "local paths collided after directory case change"));
                        }
                    }
                }
            }
        }

        #[test]
        fn collision_leaves_first_move_durable_and_second_move_pending() {
            let config = tempfile::tempdir().unwrap();
            let tree = tempfile::tempdir().unwrap();
            let root_path = tree.path().canonicalize().unwrap();
            let root = storage::directory(&root_path, false).unwrap();
            root.create_dir("Docs").unwrap();
            root.create_dir("Zoo").unwrap();
            root.write("Docs/prior", b"original").unwrap();
            let mut engine = SyncEngine::open(config.path().canonicalize().unwrap()).unwrap();
            let set = engine
                .attach_set("a".repeat(32), "recase", root_path, vec![])
                .unwrap();
            let state = engine.state_dir().unwrap();
            let base = Manifest {
                entries: BTreeMap::from([("Docs/prior".into(), valid_entry(b"original", 1, "a"))]),
            };
            engine.save_manifest(&set.id, &base).unwrap();
            let dead = tombstone(2);
            let mut progress = applied::Progress::open(&state, &set.id, &root, &base).unwrap();
            progress
                .begin(
                    &root,
                    "Docs/prior",
                    "Docs/prior",
                    base.entries.get("Docs/prior"),
                    &dead,
                    None,
                )
                .unwrap();
            let (parent, name) = storage::parent(&root, "Docs/prior", false).unwrap();
            let claim = storage::claim_with(&parent, &name, "Docs", false, |claim| {
                progress.backup(claim)
            })
            .unwrap();
            progress.commit().unwrap();
            let mut report = vec![claim.location.clone()];
            let moved_backup = claim.location.replacen("Docs/", "docs/", 1);
            drop(claim);
            drop(parent);
            engine.config.sets[0].preserved_copies = report.clone();
            engine.persist_config().unwrap();

            let mut local = Manifest {
                entries: BTreeMap::from([
                    ("Docs/history".into(), dead.clone()),
                    ("docs/history".into(), dead.clone()),
                ]),
            };
            let merged = Manifest {
                entries: BTreeMap::from([
                    ("docs/incoming".into(), valid_entry(b"x", 3, "a")),
                    ("zoo/incoming".into(), valid_entry(b"y", 4, "b")),
                ]),
            };
            let result = engine.apply_directory_recases(
                0,
                &root,
                &merged,
                &mut local,
                &mut progress,
                &mut report,
            );
            assert!(matches!(result, Err(Error::Centeral(message))
                if message == "local paths collided after directory case change"));
            assert_eq!(report, [moved_backup.as_str()]);
            let saved: Config =
                serde_json::from_slice(&engine.config_root.read("config.json").unwrap()).unwrap();
            assert_eq!(saved.sets[0].preserved_copies, report);
            assert!(
                recase::Journal::load(&state, &format!("recase-{}.json", set.id))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(root.read(&moved_backup).unwrap(), b"original");
            let mut names = root
                .entries()
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            assert_eq!(names, ["Zoo", "docs"]);
            drop(progress);
            let saved_base = engine.load_manifest(&set.id).unwrap();
            assert_eq!(saved_base, base);
            let reopened = applied::Progress::open(&state, &set.id, &root, &saved_base).unwrap();
            assert_eq!(reopened.preserved(), report);
            assert_eq!(
                reopened.overlay(&saved_base).entries,
                BTreeMap::from([("Docs/prior".into(), dead)])
            );
        }
    }

    #[test]
    fn live_parent_spelling_must_be_unambiguous_but_tombstones_do_not_own_it() {
        for (left, right) in [
            ("Docs/a", "docs/b"),
            ("Docs/Sub/a", "Docs/sub/b"),
            ("café/a", "cafe\u{301}/b"),
        ] {
            let mut manifest = Manifest {
                entries: BTreeMap::from([
                    (left.into(), valid_entry(b"a", 1, "a")),
                    (right.into(), valid_entry(b"b", 1, "a")),
                ]),
            };
            assert!(validate_manifest(&manifest).is_err());
            let dead = manifest.entries.get_mut(left).unwrap();
            dead.deleted = true;
            dead.content_hash.clear();
            dead.size = 0;
            dead.chunks = 0;
            dead.object_key = None;
            validate_manifest(&manifest).unwrap();
        }
    }

    #[tokio::test]
    async fn two_clients_recase_nested_directories_without_resurrecting_deleted_children() {
        let root = tempfile::tempdir().unwrap();
        exercise_directory_recases(root.path()).await;
    }

    async fn exercise_directory_recases(parent: &std::path::Path) {
        let provider = tempfile::tempdir_in(parent).unwrap();
        let endpoint = provider
            .path()
            .canonicalize()
            .unwrap()
            .join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let first_config = tempfile::tempdir_in(parent).unwrap();
        let second_config = tempfile::tempdir_in(parent).unwrap();
        let first_folder = tempfile::tempdir_in(parent).unwrap();
        let second_folder = tempfile::tempdir_in(parent).unwrap();
        let first_root = first_folder.path().canonicalize().unwrap();
        let second_root = second_folder.path().canonicalize().unwrap();
        std::fs::create_dir_all(first_root.join("Docs/Sub")).unwrap();
        std::fs::write(first_root.join("Docs/Sub/a"), b"keep").unwrap();
        std::fs::write(first_root.join("Docs/Sub/b"), b"remove").unwrap();
        let mut first = SyncEngine::open_with_endpoint(
            first_config.path().canonicalize().unwrap(),
            endpoint.clone(),
        )
        .unwrap();
        let mut second =
            SyncEngine::open_with_endpoint(second_config.path().canonicalize().unwrap(), endpoint)
                .unwrap();
        let set = first
            .add_set("Directories", first_root.clone(), Vec::new())
            .unwrap();
        confirm_fixture_set(&mut first, &set.id).await;
        first.sync(&set.id).await.unwrap();
        second
            .attach_set(
                set.id.clone(),
                "Directories",
                second_root.clone(),
                Vec::new(),
            )
            .unwrap();
        confirm_fixture_set(&mut second, &set.id).await;
        second.sync(&set.id).await.unwrap();
        let retained = "Docs/Sub/.centeralsync-preserved-existing/older";
        std::fs::create_dir(second_root.join("Docs/Sub/.centeralsync-preserved-existing")).unwrap();
        std::fs::write(second_root.join(retained), b"older retained bytes").unwrap();
        second.config.sets[0].preserved_copies.push(retained.into());
        second.persist_config().unwrap();
        rename_fixture_case(&first_root, "Docs", "docs");
        rename_fixture_case(&first_root.join("docs"), "Sub", "sub");
        std::fs::remove_file(first_root.join("docs/sub/b")).unwrap();
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        let actual =
            scan_directory(&storage::directory(&second_root, false).unwrap(), "b").unwrap();
        assert_eq!(
            actual.entries.keys().cloned().collect::<Vec<_>>(),
            ["docs/sub/a"]
        );
        assert_eq!(
            std::fs::read(second_root.join("docs/sub/a")).unwrap(),
            b"keep"
        );
        let rebased = "docs/sub/.centeralsync-preserved-existing/older";
        assert!(
            second.config.sets[0]
                .preserved_copies
                .contains(&rebased.into())
        );
        assert_eq!(
            std::fs::read(second_root.join(rebased)).unwrap(),
            b"older retained bytes"
        );
        assert!(
            second.config.sets[0]
                .preserved_copies
                .iter()
                .all(|path| second_root.join(path).exists())
        );
        // Returning to an earlier parent spelling must preserve every historical
        // backup and must not revive the deleted b child under a new name.
        rename_fixture_case(&first_root.join("docs"), "sub", "Sub");
        rename_fixture_case(&first_root, "docs", "Docs");
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert_eq!(
            scan_directory(&storage::directory(&second_root, false).unwrap(), "b")
                .unwrap()
                .entries
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["Docs/Sub/a"]
        );
        assert_eq!(
            std::fs::read(second_root.join(retained)).unwrap(),
            b"older retained bytes"
        );
        assert!(
            second.config.sets[0]
                .preserved_copies
                .iter()
                .all(|path| second_root.join(path).exists())
        );
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert_eq!(first.sync(&set.id).await.unwrap().changed(), 0);
        assert_eq!(second.sync(&set.id).await.unwrap().changed(), 0);
        server_task.abort();
        let _ = server_task.await;
    }

    #[test]
    fn rejects_parent_traversal_from_remote() {
        for path in [
            "../secret",
            "/absolute",
            "a//b",
            "a/./b",
            "a/../b",
            "C:\\secret",
            "a\\b",
            ".centeralsync/objects",
            "a/.centeralsync-backup-x",
            "CON.txt",
            "COM¹",
            "COM²",
            "COM³",
            "LPT¹",
            "LPT²",
            "LPT³",
            "nested/com¹.txt",
            "nested/lPt².log",
            "a.",
            "a ",
        ] {
            assert!(validate_path(path).is_err(), "accepted {path}");
        }
        for path in [
            "notes/meeting.txt",
            "COM0",
            "LPT0",
            "COM10",
            "LPT10",
            "COM⁴",
            "LPT⁴",
            "COM⁴.txt",
            "LPT⁴.txt",
            "COM¹suffix",
            "folder/LPT²-note.txt",
            "folder/file¹.txt",
        ] {
            assert!(validate_path(path).is_ok(), "rejected {path}");
        }
    }

    #[test]
    fn empty_names_receive_a_readable_fallback() {
        assert!(fallback_name("  ").starts_with("Sync "));
    }

    fn valid_entry(bytes: &[u8], modified_ms: u64, origin: &str) -> ManifestEntry {
        let hash = digest(bytes);
        ManifestEntry {
            object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
            content_hash: hash,
            size: bytes.len() as u64,
            modified_ms,
            deleted: false,
            origin: origin.into(),
            chunks: chunk_count(bytes.len() as u64, CHUNK_SIZE as u64).unwrap(),
        }
    }

    #[test]
    fn snapshot_pages_reject_changed_or_missing_identity_and_wrong_bounds() {
        let hash = digest(b"manifest");
        let first = centeral_sdk::ValueRange {
            value: Some(vec![b' '; CHUNK_SIZE]),
            content_hash: Some(hash.clone()),
            total_size: CHUNK_SIZE as u64 + 2,
        };
        assert_eq!(
            validate_snapshot_page(&first, 0, None).unwrap(),
            Some((hash.clone(), first.total_size))
        );
        let mut second = centeral_sdk::ValueRange {
            value: Some(vec![b'{', b'}']),
            content_hash: Some(hash.clone()),
            total_size: first.total_size,
        };
        let expected = Some((hash.as_str(), first.total_size));
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_ok());
        second.content_hash = Some(digest(b"another revision"));
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.content_hash = Some(hash.clone());
        second.total_size += 1;
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.total_size -= 1;
        second.value = Some(vec![b'{']);
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.value = None;
        second.content_hash = None;
        second.total_size = 0;
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        assert_eq!(validate_snapshot_page(&second, 0, None).unwrap(), None);
    }

    #[test]
    fn snapshot_content_is_verified_before_json_is_applied() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let bytes = br#"{"entries":{}}"#;
        for (expected_hash, expected_size) in [
            (digest(b"different bytes"), bytes.len() as u64),
            (digest(bytes), bytes.len() as u64 + 1),
            (digest(bytes), bytes.len() as u64),
        ] {
            let mut snapshot = storage::Temporary::new(&root).unwrap();
            snapshot.file.as_mut().unwrap().write_all(bytes).unwrap();
            let result = decode_manifest_snapshot(snapshot, &expected_hash, expected_size);
            assert_eq!(
                result.is_ok(),
                expected_hash == digest(bytes) && expected_size == bytes.len() as u64
            );
        }
    }

    fn decode_test_snapshot(bytes: &[u8], hash: &str, size: u64) -> Result<Manifest> {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let mut snapshot = storage::Temporary::new(&root).unwrap();
        snapshot.file.as_mut().unwrap().write_all(bytes).unwrap();
        let result = decode_manifest_snapshot(snapshot, hash, size);
        assert!(std::fs::read_dir(folder.path()).unwrap().next().is_none());
        result
    }

    #[test]
    fn snapshot_decodes_split_utf8_key_and_checks_trailing_input() {
        let expected = Manifest {
            entries: BTreeMap::from([("é.txt".into(), valid_entry(b"hello", 1, "ab"))]),
        };
        let json = serde_json::to_vec(&expected).unwrap();
        let key_start = json.iter().position(|byte| !byte.is_ascii()).unwrap();
        let mut bytes = vec![b' '; CHUNK_SIZE - 1 - key_start];
        bytes.extend_from_slice(&json);
        assert_eq!(&bytes[CHUNK_SIZE - 1..=CHUNK_SIZE], "é".as_bytes());
        bytes.extend_from_slice(b" \t\r\n");

        let verified =
            |bytes: &[u8]| decode_test_snapshot(bytes, &digest(bytes), bytes.len() as u64);
        assert_eq!(verified(&bytes).unwrap(), expected);

        let mut extra_value = bytes.clone();
        extra_value.extend_from_slice(b"{}");
        assert!(matches!(verified(&extra_value), Err(Error::State(e)) if e.is_syntax()));

        bytes[CHUNK_SIZE] = 0xff;
        assert!(matches!(verified(&bytes), Err(Error::State(e)) if e.is_syntax()));
    }

    #[test]
    fn snapshot_verification_errors_take_precedence_over_malformed_json() {
        let bytes = b"{";
        let size = bytes.len() as u64;
        let hash = digest(bytes);
        assert!(
            matches!(decode_test_snapshot(bytes, &hash, size), Err(Error::State(e)) if e.is_eof())
        );
        for (expected_hash, expected_size) in [(digest(b"}"), size), (hash, size + 1)] {
            assert!(matches!(
                decode_test_snapshot(bytes, &expected_hash, expected_size),
                Err(Error::Centeral(message)) if message == "legacy manifest snapshot failed content verification"
            ));
        }
    }

    #[test]
    fn rejects_invalid_ids_before_touching_folder_or_state() {
        let config = tempfile::tempdir().unwrap();
        let mut engine = SyncEngine::open(config.path().to_owned()).unwrap();
        let folder = config.path().join("must-not-be-created");
        for id in [
            "../config",
            "",
            "DEADBEEF",
            "g0000000000000000000000000000000",
        ] {
            assert!(
                engine
                    .attach_set(id, "test", folder.clone(), vec![])
                    .is_err()
            );
            assert!(engine.remove_set(id).is_err());
        }
        assert!(!folder.exists());
        assert!(config.path().join("config.json").is_file());
    }

    #[test]
    fn sync_name_limit_counts_trimmed_utf8_bytes_without_publishing_failure() {
        for (name, accepted) in [
            ("x".repeat(240), true),
            ("x".repeat(241), false),
            ("\u{e9}".repeat(120), true),
            ("\u{e9}".repeat(121), false),
            (format!("{}x", "\u{e9}".repeat(120)), false),
            (format!(" \t{}\n", "\u{e9}".repeat(120)), true),
            (format!(" \t{}\n", "x".repeat(241)), false),
        ] {
            let owned = tempfile::tempdir().unwrap();
            let root = owned.path().canonicalize().unwrap();
            let config = root.join("config");
            let folder = root.join("folder");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("keep.txt"), b"unchanged bytes").unwrap();
            let mut engine = SyncEngine::open(config.clone()).unwrap();
            let before = std::fs::read(config.join("config.json")).unwrap();
            let entries = |directory: &std::path::Path| {
                std::fs::read_dir(directory)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<BTreeSet<_>>()
            };
            let before_entries = entries(&config);
            let result = engine.add_set(name.clone(), folder.clone(), vec![]);
            if accepted {
                let saved = result.unwrap();
                assert_eq!(saved.name, name.trim());
                assert_eq!(engine.sets(), std::slice::from_ref(&saved));
                assert_eq!(
                    SyncEngine::open(config).unwrap().sets(),
                    std::slice::from_ref(&saved)
                );
            } else {
                let error = result.unwrap_err();
                assert!(matches!(&error, Error::SyncNameTooLong));
                assert_eq!(
                    error.to_string(),
                    "Folder name is too long. Shorten it and try again."
                );
                assert!(engine.sets().is_empty());
                assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
                assert!(SyncEngine::open(config.clone()).unwrap().sets().is_empty());
                assert_eq!(entries(&config), before_entries);
            }
            assert_eq!(
                std::fs::read(folder.join("keep.txt")).unwrap(),
                b"unchanged bytes"
            );
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        }
    }

    #[test]
    fn invalid_sync_name_does_not_create_missing_directories() {
        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        let config = root.join("config");
        let missing_parent = root.join("missing");
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let before_config = std::fs::read(config.join("config.json")).unwrap();
        let before_sets = engine.sets().to_vec();
        assert!(!missing_parent.exists());

        let error = engine
            .add_set("x".repeat(241), missing_parent.join("folder"), vec![])
            .unwrap_err();

        assert!(matches!(error, Error::SyncNameTooLong));
        assert!(!missing_parent.exists());
        assert_eq!(
            std::fs::read(config.join("config.json")).unwrap(),
            before_config
        );
        assert_eq!(engine.sets(), before_sets.as_slice());
        assert_eq!(
            SyncEngine::open(config).unwrap().sets(),
            before_sets.as_slice()
        );
    }

    #[test]
    fn private_storage_ancestry_handles_relative_paths_and_pinned_identity() {
        let cwd = std::env::current_dir().unwrap();
        let container = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = container.path().to_path_buf();
        let relative = absolute.strip_prefix(&cwd).unwrap();
        let pinned = storage::directory(&absolute, false).unwrap();
        let expected = storage::directory_ancestry(&absolute, &pinned).unwrap();
        assert_eq!(
            storage::directory_ancestry(relative, &pinned).unwrap(),
            expected
        );
        assert_eq!(
            storage::directory_ancestry(&relative.join("."), &pinned).unwrap(),
            expected
        );

        let current = storage::directory(std::path::Path::new("."), false).unwrap();
        assert_eq!(
            storage::directory_ancestry(std::path::Path::new(""), &current).unwrap(),
            storage::directory_ancestry(&cwd, &current).unwrap()
        );
        let other = absolute.join("other");
        std::fs::create_dir(&other).unwrap();
        let different = storage::directory(&other, false).unwrap();
        let error = storage::directory_ancestry(&absolute, &different).unwrap_err();
        assert!(error.to_string().contains("directory identity changed"));
    }

    #[test]
    fn attachments_reject_private_storage_overlap_but_accept_siblings() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let config = root.join("config");
        let descendant = config.join("inside");
        std::fs::create_dir_all(&descendant).unwrap();
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        std::fs::write(config.join("keep.txt"), b"private bytes").unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();

        for folder in [config.clone(), root.clone(), descendant] {
            let error = engine.add_set("overlap", folder, vec![]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("overlaps CenteralSync's private configuration")
            );
            assert!(engine.sets().is_empty());
            assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
            assert_eq!(
                std::fs::read(config.join("keep.txt")).unwrap(),
                b"private bytes"
            );
        }

        // A textual path prefix is not ownership: a sibling remains valid.
        let sibling = root.join("config-backup");
        let saved = engine.add_set("sibling", sibling.clone(), vec![]).unwrap();
        assert_eq!(saved.local_root, sibling);
        assert_eq!(engine.sets(), std::slice::from_ref(&saved));
        assert_eq!(
            SyncEngine::open(config).unwrap().sets(),
            std::slice::from_ref(&saved)
        );
    }

    #[tokio::test]
    async fn saved_private_storage_overlap_blocks_sync_but_remains_removable() {
        for case in ["same", "ancestor", "descendant"] {
            let container = tempfile::tempdir().unwrap();
            let root = container.path().canonicalize().unwrap();
            let config = root.join("config");
            let descendant = config.join("inside");
            std::fs::create_dir_all(&descendant).unwrap();
            let mut engine =
                SyncEngine::open_with_endpoint(config.clone(), root.join("absent-provider"))
                    .unwrap();
            let saved = engine.add_set("legacy", root.join("data"), vec![]).unwrap();
            // Model an attachment already persisted by a previous version.
            engine.config.sets[0].local_root = match case {
                "same" => config.clone(),
                "ancestor" => root,
                _ => descendant,
            };
            engine.config.sets[0].account_id = Some("a".repeat(64));
            engine.persist_config().unwrap();
            engine
                .save_manifest(&saved.id, &Manifest::default())
                .unwrap();
            std::fs::write(config.join("keep.txt"), b"private bytes").unwrap();
            let manifest = config.join("state").join(format!("{}.json", saved.id));
            let before_manifest = std::fs::read(&manifest).unwrap();
            let before_config = std::fs::read(config.join("config.json")).unwrap();
            drop(engine);

            let mut reopened = SyncEngine::open_with_endpoint(
                config.clone(),
                container.path().join("absent-provider"),
            )
            .unwrap();
            let error = reopened.sync(&saved.id).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("overlaps CenteralSync's private configuration")
            );
            assert_eq!(
                std::fs::read(config.join("config.json")).unwrap(),
                before_config
            );
            assert_eq!(std::fs::read(&manifest).unwrap(), before_manifest);
            assert_eq!(
                std::fs::read(config.join("keep.txt")).unwrap(),
                b"private bytes"
            );

            // Disabled work does not scan, and the user can still detach the old root.
            reopened.set_enabled(&saved.id, false).unwrap();
            assert_eq!(
                reopened.sync(&saved.id).await.unwrap(),
                SyncReport::default()
            );
            reopened.remove_set(&saved.id).unwrap();
            assert!(reopened.sets().is_empty());
            assert_eq!(
                std::fs::read(config.join("keep.txt")).unwrap(),
                b"private bytes"
            );
            assert!(SyncEngine::open(config).unwrap().sets().is_empty());
        }
    }

    #[test]
    fn relative_and_absolute_root_aliases_are_rejected_even_when_disabled() {
        let cwd = std::env::current_dir().unwrap();
        let folder = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = folder.path().to_path_buf();
        let relative = absolute.strip_prefix(&cwd).unwrap().to_path_buf();
        assert!(!relative.is_absolute());
        let config = tempfile::tempdir().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let mut engine = SyncEngine::open(config_path.clone()).unwrap();
        let first = engine.add_set("first", relative, vec![]).unwrap();
        std::fs::write(absolute.join("keep.txt"), b"owned bytes").unwrap();

        for enabled in [true, false] {
            engine.set_enabled(&first.id, enabled).unwrap();
            let before = std::fs::read(config_path.join("config.json")).unwrap();
            let error = engine
                .add_set("second", absolute.clone(), vec![])
                .unwrap_err();
            assert!(error.to_string().contains("already attached"));
            assert_eq!(engine.sets().len(), 1);
            assert_eq!(engine.sets()[0].id, first.id);
            assert_eq!(
                std::fs::read(config_path.join("config.json")).unwrap(),
                before
            );
            assert_eq!(
                std::fs::read(absolute.join("keep.txt")).unwrap(),
                b"owned bytes"
            );
        }
    }

    #[test]
    fn missing_registered_root_does_not_block_a_distinct_attachment() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let missing = root.join("missing");
        let distinct = root.join("distinct");
        let mut engine = SyncEngine::open(root.join("config")).unwrap();
        engine.add_set("missing", missing.clone(), vec![]).unwrap();
        std::fs::remove_dir(&missing).unwrap();

        engine
            .add_set("distinct", distinct.clone(), vec![])
            .unwrap();
        assert_eq!(engine.sets().len(), 2);
        assert!(
            !missing.exists(),
            "checking a saved root must not recreate it"
        );
        assert!(distinct.is_dir());
        assert_eq!(
            SyncEngine::open(root.join("config")).unwrap().sets().len(),
            2
        );
    }

    #[test]
    fn unsafe_registered_root_blocks_attachment_without_changing_configuration() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let replaced = root.join("replaced");
        let config = root.join("config");
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let first = engine.add_set("first", replaced.clone(), vec![]).unwrap();
        std::fs::remove_dir(&replaced).unwrap();
        std::fs::write(&replaced, b"do not replace").unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();

        let error = engine
            .add_set("second", root.join("second"), vec![])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot verify existing sync folder")
        );
        assert_eq!(engine.sets(), std::slice::from_ref(&first));
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
        assert_eq!(std::fs::read(&replaced).unwrap(), b"do not replace");

        // The new guard does not make an unavailable legacy set impossible to remove.
        let mut reopened = SyncEngine::open(config).unwrap();
        reopened.remove_set(&first.id).unwrap();
        assert!(reopened.sets().is_empty());
        assert_eq!(std::fs::read(&replaced).unwrap(), b"do not replace");
    }

    #[test]
    fn root_alias_check_does_not_authorize_parent_traversal() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let config = root.join("config");
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();
        let unsafe_root = root.join("child").join("..").join("target");

        assert!(matches!(
            engine.add_set("unsafe", unsafe_root, vec![]),
            Err(Error::UnsafePath(_))
        ));
        assert!(engine.sets().is_empty());
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
        assert!(!root.join("child").exists());
        assert!(!root.join("target").exists());
    }

    #[test]
    fn legacy_root_alias_configuration_remains_loadable_and_removable() {
        let cwd = std::env::current_dir().unwrap();
        let folder = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = folder.path().to_path_buf();
        let relative = absolute.strip_prefix(&cwd).unwrap().to_path_buf();
        let config = tempfile::tempdir().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let mut engine = SyncEngine::open(config_path.clone()).unwrap();
        let first = engine.add_set("first", absolute.clone(), vec![]).unwrap();
        let mut legacy = first.clone();
        legacy.id = "f".repeat(32);
        assert_ne!(legacy.id, first.id);
        legacy.local_root = relative;
        engine.config.sets.push(legacy.clone());
        engine.persist_config().unwrap();
        std::fs::write(absolute.join("keep.txt"), b"owned bytes").unwrap();
        drop(engine);

        let mut reopened = SyncEngine::open(config_path).unwrap();
        assert_eq!(reopened.sets().len(), 2);
        reopened.remove_set(&legacy.id).unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&first));
        assert_eq!(
            std::fs::read(absolute.join("keep.txt")).unwrap(),
            b"owned bytes"
        );
    }

    #[tokio::test]
    async fn legacy_root_aliases_block_sync_before_recovery_and_provider() {
        let cwd = std::env::current_dir().unwrap();
        let folder = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = folder.path().to_path_buf();
        let relative = absolute.strip_prefix(&cwd).unwrap().to_path_buf();
        let config = tempfile::tempdir().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let endpoint = config_path.join("absent-provider");
        let mut engine = SyncEngine::open_with_endpoint(config_path.clone(), endpoint).unwrap();
        let first = engine.add_set("first", absolute.clone(), vec![]).unwrap();
        std::fs::create_dir(absolute.join("Folder")).unwrap();
        std::fs::write(absolute.join("Folder/keep.txt"), b"owned bytes").unwrap();
        let mut legacy = first.clone();
        legacy.id = "f".repeat(32);
        assert_ne!(legacy.id, first.id);
        legacy.local_root = relative;
        engine.config.sets.push(legacy.clone());
        engine.persist_config().unwrap();

        let root = storage::directory(&absolute, false).unwrap();
        let state = engine.state_dir().unwrap();
        let journal_name = format!("recase-{}.json", first.id);
        recase::Journal::begin(
            &root,
            &state,
            &journal_name,
            "Folder".into(),
            "folder".into(),
        )
        .unwrap();
        let journal_before = storage::read_optional(&state, &journal_name).unwrap();
        for enabled in [true, false] {
            engine.config.sets[1].enabled = enabled;
            engine.persist_config().unwrap();
            let config_before = std::fs::read(config_path.join("config.json")).unwrap();
            let error = engine.sync(&first.id).await.unwrap_err();
            // A missing Provider would return CenteralUnavailable. This specific
            // ownership error must precede both IPC and the real pending recase.
            assert!(
                matches!(error, Error::Centeral(ref message) if message.contains("already attached"))
            );
            assert_eq!(
                std::fs::read(config_path.join("config.json")).unwrap(),
                config_before
            );
            assert_eq!(
                storage::read_optional(&state, &journal_name).unwrap(),
                journal_before
            );
            assert_eq!(
                root.entries()
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>(),
                vec![std::ffi::OsString::from("Folder")]
            );
            assert_eq!(
                std::fs::read(absolute.join("Folder/keep.txt")).unwrap(),
                b"owned bytes"
            );
            assert!(engine.sets().iter().all(|set| set.last_sync_ms.is_none()));
        }

        // Local removal and disable remain usable without account adoption.
        // The surviving set can finish its owned recovery through that local action.
        engine.remove_set(&legacy.id).unwrap();
        engine.set_enabled(&first.id, false).unwrap();
        assert_eq!(engine.sync(&first.id).await.unwrap(), SyncReport::default());
        assert!(
            storage::read_optional(&state, &journal_name)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            root.entries()
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("folder")]
        );
        assert_eq!(
            std::fs::read(absolute.join("folder/keep.txt")).unwrap(),
            b"owned bytes"
        );
        assert_eq!(engine.sets().len(), 1);
    }

    #[tokio::test]
    async fn sync_root_guard_preserves_missing_disabled_and_error_policies() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().canonicalize().unwrap();
        let config = root.join("config");
        let active = root.join("active");
        let missing = root.join("missing");
        let mut engine =
            SyncEngine::open_with_endpoint(config.clone(), root.join("absent-provider")).unwrap();
        let first = engine.add_set("first", active.clone(), vec![]).unwrap();
        engine.add_set("other", missing.clone(), vec![]).unwrap();
        engine.config.sets[0].account_id = Some("a".repeat(64));
        engine.persist_config().unwrap();
        std::fs::remove_dir(&missing).unwrap();
        std::fs::write(active.join("keep.txt"), b"owned bytes").unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();
        assert!(matches!(
            engine.sync(&first.id).await,
            Err(Error::CenteralUnavailable)
        ));
        assert!(!missing.exists());
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);

        std::fs::write(&missing, b"preserve unexpected object").unwrap();
        let error = engine.sync(&first.id).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot verify existing sync folder")
        );
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
        assert_eq!(
            std::fs::read(active.join("keep.txt")).unwrap(),
            b"owned bytes"
        );
        assert_eq!(
            std::fs::read(&missing).unwrap(),
            b"preserve unexpected object"
        );

        engine.set_enabled(&first.id, false).unwrap();
        std::fs::remove_file(active.join("keep.txt")).unwrap();
        std::fs::remove_dir(&active).unwrap();
        assert_eq!(engine.sync(&first.id).await.unwrap(), SyncReport::default());
        assert!(!active.exists());
        engine.set_enabled(&first.id, true).unwrap();
        assert!(
            matches!(engine.sync(&first.id).await, Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
        );
        assert!(!active.exists());
        assert_eq!(
            std::fs::read(&missing).unwrap(),
            b"preserve unexpected object"
        );

        // Exercise scan error context with a real owned missing-file error.
        // This does not simulate permissions or claim an unreadable-file scan.
        let scan_root = storage::directory(&root, false).unwrap();
        scan_root.create_dir("nested").unwrap();
        let path = "nested/naïve.txt";
        let Error::Io(original) = storage::read(&scan_root, path).unwrap_err() else {
            panic!("a missing regular file must retain its operating-system error");
        };
        let kind = original.kind();
        let code = original.raw_os_error();
        let detail = original.to_string();
        assert_eq!(kind, std::io::ErrorKind::NotFound);
        assert!(code.is_some());
        let contextual = scan_error("read file", path, Error::Io(original));
        let message = contextual.to_string();
        assert!(message.contains("read file"));
        assert!(message.contains(path));
        assert!(message.contains(&detail));
        assert!(!message.contains(root.to_string_lossy().as_ref()));
        let source = std::error::Error::source(&contextual)
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        assert_eq!(source.kind(), kind);
        assert_eq!(source.raw_os_error(), code);
        assert!(matches!(
            &contextual,
            Error::ScanIo { operation: "read file", path: actual, .. } if actual == path
        ));

        // Before an entry name is available, report the root-relative parent.
        for (prefix, expected) in [("", "."), ("nested", "nested")] {
            let error = scan_error(
                "read folder",
                prefix,
                std::io::Error::from_raw_os_error(code.unwrap()),
            );
            assert!(matches!(
                error,
                Error::ScanIo { path, .. } if path == expected
            ));
        }
        assert!(matches!(
            scan_error("read file", path, Error::UnsafePath("invalid entry".into())),
            Error::UnsafePath(value) if value == "invalid entry"
        ));
        assert!(matches!(
            scan_error(
                "read file",
                path,
                Error::Preserved {
                    message: "keep prior error".into(),
                    location: ".centeralsync-owned/prior.txt".into(),
                },
            ),
            Error::Preserved { message, location }
                if message == "keep prior error"
                    && location == ".centeralsync-owned/prior.txt"
        ));
        assert!(matches!(
            storage::read(&scan_root, path),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!root.join(path).exists());
    }

    #[tokio::test]
    async fn pending_recase_alias_blocks_remove_enable_and_disabled_sync() {
        let cwd = std::env::current_dir().unwrap();
        let folder = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = folder.path().to_path_buf();
        let relative = absolute.strip_prefix(&cwd).unwrap().to_path_buf();
        let config = tempfile::tempdir().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let mut engine = SyncEngine::open_with_endpoint(
            config_path.clone(),
            config_path.join("absent-provider"),
        )
        .unwrap();
        let first = engine.add_set("first", absolute.clone(), vec![]).unwrap();
        std::fs::create_dir(absolute.join("Folder")).unwrap();
        std::fs::write(absolute.join("Folder/keep.txt"), b"owned bytes").unwrap();
        let mut legacy = first.clone();
        legacy.id = "f".repeat(32);
        assert_ne!(legacy.id, first.id);
        legacy.local_root = relative;
        legacy.enabled = false;
        engine.config.sets[0].enabled = false;
        engine.config.sets.push(legacy.clone());
        engine.persist_config().unwrap();
        let root = storage::directory(&absolute, false).unwrap();
        let state = engine.state_dir().unwrap();
        let journal_name = format!("recase-{}.json", first.id);
        recase::Journal::begin(
            &root,
            &state,
            &journal_name,
            "Folder".into(),
            "folder".into(),
        )
        .unwrap();
        let journal_before = storage::read_optional(&state, &journal_name).unwrap();
        let config_before = std::fs::read(config_path.join("config.json")).unwrap();
        for operation in ["remove", "enable", "disabled sync"] {
            let result = match operation {
                "remove" => engine.remove_set(&first.id),
                "enable" => engine.set_enabled(&first.id, true),
                _ => engine.sync(&first.id).await.map(|_| ()),
            };
            let error = result.unwrap_err();
            assert!(
                matches!(error, Error::Centeral(ref message)
                if message.contains("already attached") && message.contains("resolve the duplicate")),
                "{operation}: {error}"
            );
            assert_eq!(
                std::fs::read(config_path.join("config.json")).unwrap(),
                config_before
            );
            assert_eq!(
                storage::read_optional(&state, &journal_name).unwrap(),
                journal_before
            );
            assert_eq!(
                root.entries()
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>(),
                vec![std::ffi::OsString::from("Folder")]
            );
            assert_eq!(
                std::fs::read(absolute.join("Folder/keep.txt")).unwrap(),
                b"owned bytes"
            );
        }
        // The other legacy attachment has no journal and remains removable.
        // Resolve ownership first, then the retained journal can complete.
        engine.remove_set(&legacy.id).unwrap();
        engine.set_enabled(&first.id, true).unwrap();
        assert!(engine.sets()[0].enabled);
        assert!(
            storage::read_optional(&state, &journal_name)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            root.entries()
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("folder")]
        );
        assert_eq!(
            std::fs::read(absolute.join("folder/keep.txt")).unwrap(),
            b"owned bytes"
        );
    }

    #[tokio::test]
    async fn expected_actions_reject_replaced_attachments_after_reloading() {
        for action in ["remove", "enable", "sync"] {
            let directory = tempfile::tempdir().unwrap();
            let original = directory.path().join("original");
            let replacement = directory.path().join("replacement");
            let config = directory.path().join("config");
            let mut reviewed = SyncEngine::open(config.clone()).unwrap();
            let expected = reviewed
                .add_set("Original", original.clone(), vec![])
                .unwrap();
            std::fs::write(original.join("keep.txt"), b"original bytes").unwrap();

            // An independent client replaces the same ID after the first client
            // captured its view. The first engine deliberately remains stale.
            let mut other = SyncEngine::open(config.clone()).unwrap();
            other.remove_set(&expected.id).unwrap();
            other
                .attach_set(&expected.id, "Replacement", replacement.clone(), vec![])
                .unwrap();
            other.set_enabled(&expected.id, false).unwrap();
            std::fs::write(replacement.join("keep.txt"), b"replacement bytes").unwrap();
            let saved = std::fs::read(config.join("config.json")).unwrap();

            let result = match action {
                "remove" => reviewed.remove_set_expected(&expected),
                "enable" => reviewed.set_enabled_expected(&expected, true),
                "sync" => reviewed.sync_expected(&expected).await.map(|_| ()),
                _ => unreachable!(),
            };
            assert!(
                matches!(result, Err(Error::Centeral(ref message))
                    if message.contains("attachment changed")),
                "{action} must refuse the replacement",
            );
            assert_eq!(std::fs::read(config.join("config.json")).unwrap(), saved);
            assert_eq!(
                std::fs::read(original.join("keep.txt")).unwrap(),
                b"original bytes"
            );
            assert_eq!(
                std::fs::read(replacement.join("keep.txt")).unwrap(),
                b"replacement bytes"
            );
        }
    }

    #[tokio::test]
    async fn expected_actions_keep_lock_admission_and_accept_current_attachments() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let expected = engine
            .add_set("Folder", directory.path().join("folder"), vec![])
            .unwrap();
        let mut other = SyncEngine::open(config.clone()).unwrap();
        let lock = storage::lock(&other.config_root).unwrap();
        assert!(engine.remove_set_expected(&expected).is_err());
        assert!(engine.set_enabled_expected(&expected, false).is_err());
        assert!(engine.sync_expected(&expected).await.is_err());
        assert_eq!(other.sets(), std::slice::from_ref(&expected));
        drop(lock);

        engine.set_enabled_expected(&expected, false).unwrap();
        let disabled = engine.sets()[0].clone();
        assert!(!disabled.enabled);
        assert_eq!(
            engine.sync_expected(&disabled).await.unwrap(),
            SyncReport::default()
        );
        engine.remove_set_expected(&disabled).unwrap();
        assert!(SyncEngine::open(config.clone()).unwrap().sets().is_empty());
        assert!(other.remove_set_expected(&expected).is_err());
        // The existing ID-only API still permits an already absent attachment.
        other.remove_set(&expected.id).unwrap();
        assert!(SyncEngine::open(config).unwrap().sets().is_empty());
    }

    #[tokio::test]
    async fn expected_actions_accept_another_clients_sync_progress_and_keep_preserved_bytes() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        // Keep failures inside an owned task so the Provider is joined even if
        // an assertion fails. All paths and both clients belong to this fixture.
        let mut exercise = tokio::spawn(async move {
            for action in ["sync", "pause", "remove"] {
                let directory = tempfile::tempdir().unwrap();
                let config = directory.path().join("config");
                let folder = directory.path().join("folder");
                let mut reviewed =
                    SyncEngine::open_with_endpoint(config.clone(), endpoint.clone()).unwrap();
                let set = reviewed.add_set("Folder", folder.clone(), vec![]).unwrap();
                confirm_fixture_set(&mut reviewed, &set.id).await;
                let expected = reviewed.sets()[0].clone();
                assert_eq!(expected.last_sync_ms, None);
                assert!(expected.preserved_copies.is_empty());
                std::fs::write(folder.join("keep.txt"), b"owned bytes").unwrap();

                let mut other =
                    SyncEngine::open_with_endpoint(config.clone(), endpoint.clone()).unwrap();
                other.sync(&set.id).await.unwrap();
                let completed_at = other.sets()[0].last_sync_ms;
                assert!(completed_at.is_some());
                // Model the ordinary persisted preservation listing separately
                // from the actual successful sync above. It must survive later
                // actions even though it was absent from the reviewed snapshot.
                let preserved = ".centeralsync-preserved-existing/older";
                std::fs::create_dir(folder.join(".centeralsync-preserved-existing")).unwrap();
                std::fs::write(folder.join(preserved), b"retained bytes").unwrap();
                {
                    let _lock = storage::lock(&other.config_root).unwrap();
                    other.reload_config().unwrap();
                    other.config.sets[0].preserved_copies.push(preserved.into());
                    other.persist_config().unwrap();
                }

                match action {
                    "sync" => {
                        reviewed.sync_expected(&expected).await.unwrap();
                    }
                    "pause" => reviewed.set_enabled_expected(&expected, false).unwrap(),
                    "remove" => reviewed.remove_set_expected(&expected).unwrap(),
                    _ => unreachable!(),
                }
                let saved = SyncEngine::open(config).unwrap();
                if action == "remove" {
                    assert!(saved.sets().is_empty());
                } else {
                    assert_eq!(saved.sets()[0].preserved_copies, [preserved]);
                    assert!(saved.sets()[0].last_sync_ms >= completed_at);
                    assert_eq!(saved.sets()[0].enabled, action != "pause");
                }
                assert_eq!(
                    std::fs::read(folder.join("keep.txt")).unwrap(),
                    b"owned bytes"
                );
                assert_eq!(
                    std::fs::read(folder.join(preserved)).unwrap(),
                    b"retained bytes"
                );
            }
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), &mut exercise).await;
        if outcome.is_err() {
            exercise.abort();
            let _ = exercise.await;
        }
        let _ = stop.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        outcome
            .expect("two-client expected-action exercise timed out")
            .expect("two-client expected-action exercise failed");
        shutdown
            .expect("owned Provider server did not stop")
            .expect("owned Provider server failed")
            .expect("owned Provider server returned an error");
    }

    #[test]
    fn stale_engine_configuration_preserves_other_writer_and_lock_rejects_overlap() {
        let config = tempfile::tempdir().unwrap();
        let first_folder = tempfile::tempdir().unwrap();
        let second_folder = tempfile::tempdir().unwrap();
        let mut first = SyncEngine::open(config.path().to_owned()).unwrap();
        let mut second = SyncEngine::open(config.path().to_owned()).unwrap();
        first
            .add_set("first", first_folder.path().to_owned(), vec![])
            .unwrap();
        second
            .add_set("second", second_folder.path().to_owned(), vec![])
            .unwrap();
        assert_eq!(second.sets().len(), 2);
        let lock = storage::lock(&first.config_root).unwrap();
        assert!(
            second
                .set_enabled(&second.sets()[0].id.clone(), false)
                .is_err()
        );
        drop(lock);
        assert_eq!(
            SyncEngine::open(config.path().to_owned())
                .unwrap()
                .sets()
                .len(),
            2
        );
    }

    #[test]
    fn download_publication_refuses_changed_parent_or_destination_without_committing() {
        const SET: &str = "0123456789abcdef0123456789abcdef";
        const PATH: &str = "folder/note.txt";
        for boundary in [
            "before_begin",
            "after_begin",
            "after_publish",
            "replace_destination",
        ] {
            for original in [None, Some(b"original".as_slice())] {
                let owned = tempfile::tempdir().unwrap();
                let canonical = owned.path().canonicalize().unwrap();
                let root = storage::directory(&canonical.join("root"), true).unwrap();
                let state = storage::directory(&canonical.join("state"), true).unwrap();
                root.create_dir("folder").unwrap();
                let (parent, name) = storage::parent(&root, PATH, false).unwrap();
                let mut baseline = Manifest::default();
                if let Some(bytes) = original {
                    storage::atomic_write(&parent, &name, bytes).unwrap();
                    baseline.entries.insert(
                        PATH.into(),
                        valid_entry(bytes, 10, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                    );
                }
                let saved = serde_json::to_vec(&baseline).unwrap();
                let manifest_name = format!("{SET}.json");
                storage::atomic_write(&state, &manifest_name, &saved).unwrap();
                let journal_name = format!("applied-{SET}.json");
                let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
                let mut stage = storage::Temporary::new(&parent).unwrap();
                stage.file.as_mut().unwrap().write_all(b"download").unwrap();
                let staged = stage.file.as_ref().unwrap().metadata().unwrap();
                let staged_identity = (staged.dev(), staged.ino());
                let moved_root = root.try_clone().unwrap();
                let move_parent = move || {
                    moved_root.rename("folder", &moved_root, "moved").unwrap();
                    moved_root.create_dir("folder").unwrap();
                    moved_root
                        .write("folder/local.txt", b"new folder local")
                        .unwrap();
                };
                match boundary {
                    "before_begin" => move_parent(),
                    "after_begin" => stage.publication_after_begin = Some(Box::new(move_parent)),
                    "after_publish" => {
                        stage.publication_after_publish = Some(Box::new(move_parent))
                    }
                    "replace_destination" => {
                        let destination = parent.try_clone().unwrap();
                        stage.publication_after_publish = Some(Box::new(move || {
                            destination.remove_file("note.txt").unwrap();
                            destination
                                .write("note.txt", b"later local replacement")
                                .unwrap();
                        }));
                    }
                    _ => unreachable!(),
                }
                let incoming = valid_entry(b"download", 20, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
                let error = publish_download_recorded(
                    stage,
                    &parent,
                    &name,
                    PATH,
                    &incoming,
                    &root,
                    DownloadProgress {
                        local: baseline.entries.get(PATH),
                        baseline: baseline.entries.get(PATH),
                        journal: &mut progress,
                        verification: &mut FileVerification::default(),
                    },
                )
                .unwrap_err();
                let Error::Centeral(message) = error else {
                    panic!("unexpected publication error: {error}");
                };
                if boundary == "before_begin" {
                    assert!(message.contains("uncommitted download removed"));
                } else {
                    assert!(message.contains("downloaded bytes retained as"));
                    assert!(message.contains("original directory (device "));
                    assert!(message.contains("its current path is unverified"));
                }
                assert_eq!(*progress.overlay(&baseline), baseline);
                assert_eq!(
                    storage::read_optional(&state, &manifest_name).unwrap(),
                    Some(saved.clone())
                );
                if boundary == "replace_destination" {
                    assert_eq!(root.read(PATH).unwrap(), b"later local replacement");
                } else {
                    assert!(storage::read_optional(&root, PATH).unwrap().is_none());
                    assert_eq!(root.read("folder/local.txt").unwrap(), b"new folder local");
                }
                // The completed staged inode remains reachable through the held
                // original directory even when its former logical path moved.
                let retained = parent
                    .entries()
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .filter(|name| {
                        let metadata = parent.symlink_metadata(name).unwrap();
                        metadata.is_file() && (metadata.dev(), metadata.ino()) == staged_identity
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    retained.is_empty(),
                    boundary == "before_begin",
                    "{boundary}"
                );
                for retained in &retained {
                    assert_eq!(parent.read(retained).unwrap(), b"download");
                }
                let published = matches!(boundary, "after_publish" | "replace_destination");
                if published {
                    if boundary == "after_publish" {
                        assert_eq!(parent.read(&name).unwrap(), b"download");
                    }
                    let recoveries = parent
                        .entries()
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name())
                        .filter(|name| {
                            name.to_str()
                                .is_some_and(|name| name.starts_with(".centeralsync-preserved-"))
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(recoveries.len(), usize::from(original.is_some()));
                    if let Some(bytes) = original {
                        let backup = parent.open_dir(&recoveries[0]).unwrap();
                        assert_eq!(backup.read(&name).unwrap(), bytes);
                    }
                } else {
                    assert_eq!(
                        storage::read_optional(&parent, &name).unwrap(),
                        original.map(<[u8]>::to_vec)
                    );
                }
                if boundary == "before_begin" {
                    // Refusal before Begin owns no mutation. Repeating it must
                    // not leave one completed private staging file per retry.
                    for _ in 0..2 {
                        let mut repeated = storage::Temporary::new(&parent).unwrap();
                        repeated
                            .file
                            .as_mut()
                            .unwrap()
                            .write_all(b"download")
                            .unwrap();
                        let error = publish_download_recorded(
                            repeated,
                            &parent,
                            &name,
                            PATH,
                            &incoming,
                            &root,
                            DownloadProgress {
                                local: baseline.entries.get(PATH),
                                baseline: baseline.entries.get(PATH),
                                journal: &mut progress,
                                verification: &mut FileVerification::default(),
                            },
                        )
                        .unwrap_err();
                        assert!(error.to_string().contains("uncommitted download removed"));
                        assert_eq!(
                            parent.entries().unwrap().count(),
                            usize::from(original.is_some())
                        );
                        assert_eq!(
                            storage::read_optional(&parent, &name).unwrap(),
                            original.map(<[u8]>::to_vec)
                        );
                        assert_eq!(root.read("folder/local.txt").unwrap(), b"new folder local");
                        assert!(
                            storage::read_optional(&state, &journal_name)
                                .unwrap()
                                .is_none()
                        );
                        assert_eq!(*progress.overlay(&baseline), baseline);
                    }
                }
                let pending = boundary != "before_begin";
                assert_eq!(
                    storage::read_optional(&state, &journal_name)
                        .unwrap()
                        .is_some(),
                    pending
                );
                drop(progress);
                for _ in 0..2 {
                    let mut reopened =
                        applied::Progress::open(&state, SET, &root, &baseline).unwrap();
                    let recovery_before = storage::read_optional(&state, &journal_name).unwrap();
                    let recovered = reopened.recover(&root);
                    if pending {
                        assert!(recovered.is_err(), "{boundary}");
                    } else {
                        recovered.unwrap();
                    }
                    assert_eq!(
                        storage::read_optional(&state, &journal_name).unwrap(),
                        recovery_before
                    );
                    assert_eq!(*reopened.overlay(&baseline), baseline);
                    assert_eq!(
                        storage::read_optional(&state, &manifest_name).unwrap(),
                        Some(saved.clone())
                    );
                }
                for retained in retained {
                    assert_eq!(parent.read(retained).unwrap(), b"download");
                }
            }
        }

        // If the private name no longer denotes the opened stage, cleanup must
        // not unlink the replacement or pretend to know the download's path.
        let owned = tempfile::tempdir().unwrap();
        let root = storage::directory(&owned.path().canonicalize().unwrap(), false).unwrap();
        let mut stage = storage::Temporary::new(&root).unwrap();
        stage.file.as_mut().unwrap().write_all(b"download").unwrap();
        let metadata = stage.file.as_ref().unwrap().metadata().unwrap();
        let identity = (metadata.dev(), metadata.ino());
        let stage_name = root
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .find(|name| {
                let metadata = root.symlink_metadata(name).unwrap();
                (metadata.dev(), metadata.ino()) == identity
            })
            .unwrap();
        let prepared = stage.prepare_publication().unwrap();
        root.rename(&stage_name, &root, "retained-download")
            .unwrap();
        root.write(&stage_name, b"later local replacement").unwrap();
        let (refused_name, _) = prepared.discard_unpublished().unwrap_err();
        assert_eq!(std::ffi::OsStr::new(&refused_name), stage_name.as_os_str());
        assert_eq!(root.read(&stage_name).unwrap(), b"later local replacement");
        assert_eq!(root.read("retained-download").unwrap(), b"download");
    }

    #[test]
    fn failed_download_content_sync_can_retry_without_pending_mutation() {
        const SET: &str = "0123456789abcdef0123456789abcdef";
        for original in [None, Some(b"original".as_slice())] {
            let owned = tempfile::tempdir().unwrap();
            let canonical = owned.path().canonicalize().unwrap();
            let root = storage::directory(&canonical.join("root"), true).unwrap();
            let state = storage::directory(&canonical.join("state"), true).unwrap();
            let mut baseline = Manifest::default();
            if let Some(bytes) = original {
                storage::atomic_write(&root, "note.txt", bytes).unwrap();
                baseline.entries.insert(
                    "note.txt".into(),
                    valid_entry(bytes, 10, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                );
            }
            let manifest_name = format!("{SET}.json");
            let saved = serde_json::to_vec(&baseline).unwrap();
            storage::atomic_write(&state, &manifest_name, &saved).unwrap();
            let journal_name = format!("applied-{SET}.json");
            let incoming = valid_entry(b"download", 20, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
            let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            let mut stage = storage::Temporary::new(&root).unwrap();
            stage.file.as_mut().unwrap().write_all(b"download").unwrap();
            stage.publication_sync_error = Some(std::io::ErrorKind::Other);
            let error = publish_download_recorded(
                stage,
                &root,
                "note.txt",
                "note.txt",
                &incoming,
                &root,
                DownloadProgress {
                    local: baseline.entries.get("note.txt"),
                    baseline: baseline.entries.get("note.txt"),
                    journal: &mut progress,
                    verification: &mut FileVerification::default(),
                },
            )
            .unwrap_err();
            assert!(matches!(
                error,
                Error::Io(error) if error.kind() == std::io::ErrorKind::Other
                    && error.to_string() == "injected publication content sync failure"
            ));
            assert_eq!(*progress.overlay(&baseline), baseline);
            assert_eq!(
                storage::read_optional(&root, "note.txt").unwrap(),
                original.map(<[u8]>::to_vec)
            );
            assert_eq!(
                storage::read_optional(&state, &manifest_name).unwrap(),
                Some(saved.clone())
            );
            assert!(
                storage::read_optional(&state, &journal_name)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                root.entries().unwrap().count(),
                usize::from(original.is_some())
            );
            drop(progress);

            // Reopening cannot revive a mutation that never reached Begin.
            for _ in 0..2 {
                let mut reopened = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
                reopened.recover(&root).unwrap();
                assert_eq!(*reopened.overlay(&baseline), baseline);
            }
            let mut retry = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            let mut stage = storage::Temporary::new(&root).unwrap();
            stage.file.as_mut().unwrap().write_all(b"download").unwrap();
            let preserved = publish_download_recorded(
                stage,
                &root,
                "note.txt",
                "note.txt",
                &incoming,
                &root,
                DownloadProgress {
                    local: baseline.entries.get("note.txt"),
                    baseline: baseline.entries.get("note.txt"),
                    journal: &mut retry,
                    verification: &mut FileVerification::default(),
                },
            )
            .unwrap();
            assert_eq!(root.read("note.txt").unwrap(), b"download");
            if let Some(bytes) = original {
                assert_eq!(root.read(preserved.as_ref().unwrap()).unwrap(), bytes);
            } else {
                assert!(preserved.is_none());
            }
            let merged = Manifest {
                entries: BTreeMap::from([("note.txt".into(), incoming)]),
            };
            assert_eq!(*retry.overlay(&baseline), merged);
            drop(retry);
            let mut reopened = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            reopened.recover(&root).unwrap();
            assert_eq!(*reopened.overlay(&baseline), merged);
            assert_eq!(
                reopened.preserved(),
                preserved.into_iter().collect::<Vec<_>>()
            );
            assert_eq!(
                storage::read_optional(&state, &manifest_name).unwrap(),
                Some(saved)
            );
        }
    }

    #[test]
    fn atomic_replacement_preserves_previous_bytes_when_target_is_unsafe() {
        let root = tempfile::tempdir().unwrap();
        let dir = storage::directory(root.path(), false).unwrap();
        std::fs::write(root.path().join("note.txt"), b"old").unwrap();
        storage::atomic_write(&dir, "note.txt", b"new").unwrap();
        assert_eq!(std::fs::read(root.path().join("note.txt")).unwrap(), b"new");
        std::fs::create_dir(root.path().join("folder")).unwrap();
        std::fs::write(root.path().join("folder/keep.txt"), b"keep").unwrap();
        assert!(storage::atomic_write(&dir, "folder", b"replacement").is_err());
        assert_eq!(
            std::fs::read(root.path().join("folder/keep.txt")).unwrap(),
            b"keep"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_roots_ancestors_and_files_without_touching_external_bytes() {
        use std::os::unix::fs::symlink;
        let folder = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(external.path().join("keep.txt"), b"keep").unwrap();
        symlink(external.path(), folder.path().join("escape")).unwrap();
        symlink(
            external.path().join("keep.txt"),
            folder.path().join("link.txt"),
        )
        .unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        assert!(storage::directory(&folder.path().join("escape"), false).is_err());
        assert!(storage::parent(&root, "escape/keep.txt", true).is_err());
        assert!(storage::read(&root, "link.txt").is_err());
        assert!(storage::remove(&root, "link.txt").is_err());
        assert!(storage::atomic_write(&root, "link.txt", b"bad").is_err());
        assert!(scan_directory(&root, "a").is_err());
        assert_eq!(
            std::fs::read(external.path().join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn malformed_manifests_and_case_or_directory_aliases_fail_closed() {
        let good = valid_entry(b"hello", 1, "a");
        let mut manifest = Manifest {
            entries: BTreeMap::from([("hello.txt".into(), good.clone())]),
        };
        assert!(validate_manifest(&manifest).is_ok());
        manifest.entries.get_mut("hello.txt").unwrap().chunks = u32::MAX;
        assert!(validate_manifest(&manifest).is_err());
        let unicode = Manifest {
            entries: BTreeMap::from([
                ("é.txt".into(), valid_entry(b"a", 1, "a")),
                ("e\u{301}.txt".into(), valid_entry(b"b", 1, "b")),
            ]),
        };
        assert!(validate_manifest(&unicode).is_err());
        manifest.entries.insert("hello.txt".into(), good.clone());
        manifest.entries.insert("HELLO.txt".into(), good.clone());
        assert!(validate_manifest(&manifest).is_err());
        manifest.entries.remove("HELLO.txt");
        manifest.entries.insert("hello.txt/child".into(), good);
        assert!(validate_manifest(&manifest).is_err());

        // Capital sigma must keep the same portable identity at a word boundary.
        for (first, second) in [
            ("ΟΣ", "οσ"),
            ("ΟΣ/a.txt", "οσ/b.txt"),
            ("ΟΣ", "οσ/child.txt"),
        ] {
            let aliases = Manifest {
                entries: BTreeMap::from([
                    (first.into(), valid_entry(b"a", 1, "a")),
                    (second.into(), valid_entry(b"b", 1, "b")),
                ]),
            };
            assert!(
                validate_manifest(&aliases).is_err(),
                "accepted {first} and {second}"
            );
        }
        for path in ["ΟΣ", "οσ", "ος", "ß", "ss", "strasse", "straße"] {
            let single = Manifest {
                entries: BTreeMap::from([(path.into(), valid_entry(b"a", 1, "a"))]),
            };
            assert!(validate_manifest(&single).is_ok(), "rejected {path}");
        }
        // This targeted rule is not Unicode full case folding.
        for (first, second) in [("οσ", "ος"), ("ß", "ss"), ("strasse", "straße")] {
            let distinct = Manifest {
                entries: BTreeMap::from([
                    (first.into(), valid_entry(b"a", 1, "a")),
                    (second.into(), valid_entry(b"b", 1, "b")),
                ]),
            };
            assert!(
                validate_manifest(&distinct).is_ok(),
                "merged {first} and {second}"
            );
        }
        for (deleted_path, live_path) in [("ΟΣ", "οσ"), ("οσ", "ΟΣ")] {
            let mut deleted = valid_entry(b"old", 1, "a");
            deleted.deleted = true;
            deleted.content_hash.clear();
            deleted.size = 0;
            deleted.chunks = 0;
            deleted.object_key = None;
            let renamed = Manifest {
                entries: BTreeMap::from([
                    (deleted_path.into(), deleted),
                    (live_path.into(), valid_entry(b"new", 2, "b")),
                ]),
            };
            assert!(
                validate_manifest(&renamed).is_ok(),
                "rejected rename {deleted_path} to {live_path}"
            );
        }

        // Count bytes in the original spelling, not characters or normalized text.
        for (component, accepted) in [
            ("a".repeat(255), true),
            ("a".repeat(256), false),
            (format!("{}a", "é".repeat(127)), true),
            ("é".repeat(128), false),
            (format!("{}abc", "😀".repeat(63)), true),
            ("😀".repeat(64), false),
            ("e\u{301}".repeat(85), true),
            (format!("{}a", "e\u{301}".repeat(85)), false),
        ] {
            for path in [component.clone(), format!("parent/{component}/leaf.txt")] {
                let selected = Manifest {
                    entries: BTreeMap::from([(path.clone(), valid_entry(b"content", 1, "a"))]),
                };
                // Legacy JSON and structural validation must still accept both lengths.
                let historical: Manifest =
                    serde_json::from_slice(&serde_json::to_vec(&selected).unwrap()).unwrap();
                validate_manifest(&historical).unwrap();
                if accepted {
                    validate_live_path_lengths(&historical).unwrap();
                } else {
                    let error = validate_live_path_lengths(&historical).unwrap_err();
                    assert!(matches!(
                        &error,
                        Error::NameTooLong { path: rejected, component: name }
                            if rejected == &path && name == &component
                    ));
                    let message = error.to_string();
                    assert!(message.contains(&path));
                    assert!(message.contains("Shorten the name"));
                    assert!(message.contains("device where it was created"));
                }
            }
        }
        let nested = Manifest {
            entries: BTreeMap::from([(
                format!("{}/{}", "a".repeat(200), "b".repeat(200)),
                valid_entry(b"nested", 1, "a"),
            )]),
        };
        validate_manifest(&nested).unwrap();
        validate_live_path_lengths(&nested).unwrap();

        let old_path = "é".repeat(128);
        let legacy = Manifest {
            entries: BTreeMap::from([(old_path.clone(), valid_entry(b"kept", 1, "a"))]),
        };
        let mut parsed = Manifest::default();
        for record in outgoing_records(&legacy, &Manifest::default()).unwrap() {
            apply_record(&mut parsed, &record).unwrap();
        }
        assert_eq!(parsed, legacy, "old live entry records remain readable");
        assert!(validate_live_path_lengths(&parsed).is_err());

        // A local rename or deletion supersedes the incompatible live name.
        for local in [
            Manifest::default(),
            Manifest {
                entries: BTreeMap::from([("short.txt".into(), valid_entry(b"kept", 2, "a"))]),
            },
        ] {
            let (repaired, actions, conflicts) = merge_manifests(&legacy, &local, &legacy, "a", 2);
            assert_eq!(conflicts, 0);
            assert!(repaired.entries[&old_path].deleted);
            assert!(actions.contains(&Action::DeleteRemote(old_path.clone())));
            if !local.entries.is_empty() {
                assert!(actions.contains(&Action::Upload("short.txt".into())));
            }
            validate_manifest(&repaired).unwrap();
            validate_live_path_lengths(&repaired).unwrap();
            let mut replayed = legacy.clone();
            for record in outgoing_records(&repaired, &legacy).unwrap() {
                apply_record(&mut replayed, &record).unwrap();
                validate_manifest(&replayed).unwrap();
                validate_live_path_lengths(&replayed).unwrap();
            }
            assert_eq!(replayed, repaired);

            // A received repair must still delete the old local Windows filename.
            let (received, actions, conflicts) =
                merge_manifests(&legacy, &legacy, &repaired, "b", 3);
            assert_eq!(conflicts, 0);
            assert_eq!(received, repaired);
            assert!(actions.contains(&Action::DeleteLocal(old_path.clone())));
            validate_manifest(&received).unwrap();
            validate_live_path_lengths(&received).unwrap();
        }
    }

    #[test]
    fn immutable_objects_keep_legacy_addressing_and_distinguish_chunk_layouts() {
        let mut entry = valid_entry(b"bytes", 1, "a");
        let small = chunk_path("note.txt", &entry, 0);
        entry.object_key = Some(format!("{}-524288", entry.content_hash));
        let big = chunk_path("note.txt", &entry, 0);
        entry.object_key = None;
        let legacy = chunk_path("note.txt", &entry, 0);
        assert_ne!(small, big);
        assert_ne!(small, legacy);
        assert_eq!(
            legacy,
            format!(".centeralsync/objects/{}/00000000", digest(b"note.txt"))
        );
    }

    #[test]
    fn local_edits_and_deletion_cannot_be_overwritten_after_scan() {
        let folder = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("note.txt"), b"before").unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let config_root = storage::directory(config.path(), false).unwrap();
        let scanned = scan_directory(&root, "a").unwrap();
        std::fs::write(folder.path().join("note.txt"), b"after").unwrap();
        assert!(
            FileVerification::default()
                .verified_snapshot(
                    &root,
                    "note.txt",
                    &scanned.entries["note.txt"],
                    &config_root
                )
                .is_err()
        );
        assert!(
            FileVerification::default()
                .verify_current(&root, "note.txt", Some(&scanned.entries["note.txt"]))
                .is_err()
        );
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"after"
        );
    }

    #[test]
    fn entry_log_is_order_independent_and_tombstones_survive_replay() {
        let older = EntryRecord {
            path: "note.txt".into(),
            entry: valid_entry(b"older", 1, "a"),
        };
        let newer = EntryRecord {
            path: "note.txt".into(),
            entry: valid_entry(b"newer", 2, "b"),
        };
        let mut tombstone = newer.entry.clone();
        tombstone.deleted = true;
        tombstone.modified_ms = 3;
        tombstone.content_hash.clear();
        tombstone.size = 0;
        tombstone.chunks = 0;
        tombstone.object_key = None;
        let deletion = EntryRecord {
            path: "note.txt".into(),
            entry: tombstone.clone(),
        };
        for records in [[&older, &newer, &deletion], [&deletion, &newer, &older]] {
            let mut manifest = Manifest::default();
            for record in records {
                apply_record(&mut manifest, &serde_json::to_vec(record).unwrap()).unwrap();
            }
            assert_eq!(manifest.entries["note.txt"], tombstone);
        }
        assert!(apply_record(&mut Manifest::default(), b"{\"path\":\"../bad\"}").is_err());
    }

    #[test]
    fn recreated_target_survives_publication_and_restore_attempts() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        std::fs::write(folder.path().join("note.txt"), b"previous").unwrap();
        let expected = valid_entry(b"previous", 1, "a");
        let claim = preserve_current(&root, "note.txt", Some(&expected))
            .unwrap()
            .unwrap();
        std::fs::write(folder.path().join("note.txt"), b"recreated by editor").unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote")
            .unwrap();
        assert!(download.publish("note.txt").is_err());
        assert!(claim.restore(&root).is_err());
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"recreated by editor"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location)).unwrap(),
            b"previous"
        );
    }

    #[test]
    fn open_editor_can_finish_writing_preserved_inode_after_replacement() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        std::fs::write(folder.path().join("note.txt"), b"before").unwrap();
        let mut editor = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.path().join("note.txt"))
            .unwrap();
        let expected = valid_entry(b"before", 1, "a");
        let claim = preserve_current(&root, "note.txt", Some(&expected))
            .unwrap()
            .unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote")
            .unwrap();
        download.publish("note.txt").unwrap();
        editor.write_all(b"editor").unwrap();
        editor.sync_all().unwrap();
        drop(editor);
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"remote"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location)).unwrap(),
            b"editor"
        );
        assert_eq!(scan_directory(&root, "a").unwrap().entries.len(), 1);
    }

    #[test]
    fn recovery_only_directory_to_file_releases_inspection_handle() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("a")).unwrap();
        std::fs::create_dir(folder.path().join("a/.centeralsync-preserved-existing")).unwrap();
        std::fs::write(
            folder
                .path()
                .join("a/.centeralsync-preserved-existing/prior.txt"),
            b"prior recovery bytes",
        )
        .unwrap();
        let root = storage::directory(&folder.path().canonicalize().unwrap(), false).unwrap();
        let claim = prepare_target(&root, "a", None).unwrap().unwrap();
        assert!(!folder.path().join("a").exists());
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"incoming file bytes")
            .unwrap();
        download.publish("a").unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("a")).unwrap(),
            b"incoming file bytes"
        );
        assert_eq!(
            std::fs::read(
                folder
                    .path()
                    .join(&claim.location)
                    .join(".centeralsync-preserved-existing/prior.txt")
            )
            .unwrap(),
            b"prior recovery bytes"
        );
        let scan = scan_directory(&root, "a").unwrap();
        assert_eq!(scan.entries.len(), 1);
        assert!(scan.entries.contains_key("a"));
    }

    #[test]
    fn directory_to_file_keeps_recovery_bytes_and_late_editor_children() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("a")).unwrap();
        std::fs::create_dir(folder.path().join("a/.centeralsync-preserved-existing")).unwrap();
        std::fs::write(
            folder
                .path()
                .join("a/.centeralsync-preserved-existing/prior.txt"),
            b"prior",
        )
        .unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let editor_directory = storage::directory(&folder.path().join("a"), false).unwrap();
        let claim = prepare_target(&root, "a", None).unwrap().unwrap();
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        editor_directory
            .open_with("late.txt", &options)
            .unwrap()
            .write_all(b"late edit")
            .unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote file")
            .unwrap();
        download.publish("a").unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("a")).unwrap(),
            b"remote file"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location).join("late.txt")).unwrap(),
            b"late edit"
        );
        assert_eq!(
            std::fs::read(
                folder
                    .path()
                    .join(&claim.location)
                    .join(".centeralsync-preserved-existing/prior.txt")
            )
            .unwrap(),
            b"prior"
        );
        std::fs::create_dir(folder.path().join("nonempty")).unwrap();
        std::fs::write(folder.path().join("nonempty/keep.txt"), b"keep").unwrap();
        assert!(prepare_target(&root, "nonempty", None).is_err());
        assert_eq!(
            std::fs::read(folder.path().join("nonempty/keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn failed_claim_recovery_location_survives_configuration_reload() {
        let config = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut engine = SyncEngine::open(config.path().to_owned()).unwrap();
        engine
            .add_set("recovery", folder.path().to_owned(), vec![])
            .unwrap();
        let location = ".centeralsync-preserved-example/note.txt".to_owned();
        let error = engine.record_preservation_error(
            0,
            Error::Preserved {
                message: "target recreated".into(),
                location: location.clone(),
            },
        );
        assert!(error.to_string().contains(&location));
        let reopened = SyncEngine::open(config.path().to_owned()).unwrap();
        assert_eq!(reopened.sets()[0].preserved_copies, vec![location]);
    }

    #[tokio::test]
    async fn desktop_upload_retry_keeps_unpublished_chunks_and_reopens_observed_progress() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::{Arc, Mutex};

        // Legacy callers retain their Copy phase/count contract and receive no
        // byte callbacks. Rich callbacks sample actual chunk boundaries and clear
        // an interrupted file when the original observation owner is dropped.
        let mut legacy = Vec::new();
        {
            let mut callback = |value| legacy.push(value);
            let mut observation = RunObservation::new(Some(SyncObserver::Legacy(&mut callback)));
            observation.phase(SyncPhase::Downloading);
            observation.start_file("sample.bin", SyncFileDirection::Download, 300_000);
            observation.transferred(300_000);
            observation.applying_file();
        }
        assert_eq!(
            legacy.iter().map(|value| value.phase).collect::<Vec<_>>(),
            [SyncPhase::Preparing, SyncPhase::Downloading]
        );
        let mut sampled = Vec::new();
        {
            let mut callback = |value| sampled.push(value);
            let mut observation = RunObservation::new(Some(SyncObserver::Files(&mut callback)));
            observation.phase(SyncPhase::Uploading);
            observation.start_file("sample.bin", SyncFileDirection::Upload, 300_000);
            for _ in 0..8 {
                observation.transferred(32_768);
            }
            observation.transferred(37_856);
            observation.clear_file();
            observation.start_file("next.bin", SyncFileDirection::Upload, 99);
            observation.transferred(17);
            // Simulate dropping the original future before its next boundary.
        }
        let files: Vec<_> = sampled
            .iter()
            .filter_map(|value| value.file.as_ref())
            .collect();
        assert_eq!(
            files
                .iter()
                .map(|file| file.observed_bytes)
                .collect::<Vec<_>>(),
            [0, 262_144, 300_000, 0]
        );
        assert!(Arc::ptr_eq(
            &files[0].relative_path,
            &files[1].relative_path
        ));
        assert!(Arc::ptr_eq(
            &files[1].relative_path,
            &files[2].relative_path
        ));
        assert_eq!(files[3].relative_path.as_ref(), "next.bin");
        assert!(sampled.last().unwrap().file.is_none());

        struct HeldReply {
            reached: tokio::sync::oneshot::Sender<()>,
            release: tokio::sync::oneshot::Receiver<()>,
            resumed: tokio::sync::oneshot::Sender<()>,
        }
        struct LostReply {
            service: centeral::service::CenteralService,
            writes: Arc<Mutex<Vec<usize>>>,
            held_reply: Mutex<Option<HeldReply>>,
        }
        impl centeral_sdk::Handler for LostReply {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                let write_number = if let Request::FilePut { bytes, .. } = &request {
                    let mut writes = self.writes.lock().unwrap();
                    writes.push(bytes.len());
                    writes.len()
                } else {
                    0
                };
                let response = centeral_sdk::Handler::handle(&self.service, app_id, request).await;
                if write_number == 3 {
                    assert!(matches!(response, Response::Applied));
                    let held = self.held_reply.lock().unwrap().take();
                    let held = held.expect("one original held reply");
                    let _ = held.reached.send(());
                    let _ = held.release.await;
                    let _ = held.resumed.send(());
                }
                if write_number == 2 {
                    assert!(matches!(response, Response::Applied));
                    // The real Provider has committed this chunk; simulate a
                    // failed reply before Sync can publish its manifest record.
                    Response::Error {
                        code: "fixture_lost_reply".into(),
                        message: "Owned fixture lost a committed chunk reply".into(),
                    }
                } else {
                    response
                }
            }
        }

        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let writes = Arc::new(Mutex::new(Vec::new()));
        let (reached, mut reached_reply) = tokio::sync::oneshot::channel();
        let (release_reply, release) = tokio::sync::oneshot::channel();
        let (completed, completed_reply) = tokio::sync::oneshot::channel();
        let server = centeral_sdk::Server::bind(
            &endpoint,
            LostReply {
                service: centeral::service::CenteralService::open(provider.path().join("data"))
                    .unwrap(),
                writes: writes.clone(),
                held_reply: Mutex::new(Some(HeldReply {
                    reached,
                    release,
                    resumed: completed,
                })),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let endpoint_check = endpoint.clone();
        let mut exercise = tokio::spawn(async move {
            let config = tempfile::tempdir().unwrap();
            let folder = tempfile::tempdir().unwrap();
            let bytes = (0..(524_288 * 2 + 17))
                .map(|index| (index % 251) as u8)
                .collect::<Vec<_>>();
            std::fs::write(folder.path().join("large.bin"), &bytes).unwrap();
            let mut engine =
                SyncEngine::open_with_endpoint(config.path().to_owned(), endpoint.clone()).unwrap();
            let set = engine
                .add_set("Retry", folder.path().to_owned(), vec![])
                .unwrap();
            confirm_fixture_set(&mut engine, &set.id).await;
            let expected = engine
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut failed_observations = Vec::new();
            let failure = engine
                .sync_expected_observed_files(&expected, &mut |value| {
                    failed_observations.push(value)
                })
                .await
                .unwrap_err();
            let failed_progress: Vec<_> = failed_observations
                .iter()
                .map(|value| value.progress)
                .collect();
            assert!(failure.to_string().contains("lost a committed chunk reply"));
            assert_eq!(failed_progress.first().unwrap().phase, SyncPhase::Preparing);
            assert!(
                failed_progress
                    .iter()
                    .any(|value| value.phase == SyncPhase::Scanning
                        && value.planned_changes.is_none())
            );
            assert_eq!(
                failed_progress.last(),
                Some(&SyncProgress {
                    phase: SyncPhase::Uploading,
                    completed_changes: 0,
                    planned_changes: Some(1),
                }),
                "a lost committed chunk reply is not a completed file action"
            );
            let failed_files: Vec<_> = failed_observations
                .iter()
                .filter_map(|value| value.file.as_ref())
                .collect();
            assert_eq!(
                failed_files
                    .iter()
                    .map(|file| file.observed_bytes)
                    .collect::<Vec<_>>(),
                [0, 524_288]
            );
            assert!(
                failed_files
                    .iter()
                    .all(|file| file.relative_path.as_ref() == "large.bin"
                        && file.direction == SyncFileDirection::Upload
                        && file.expected_size == bytes.len() as u64)
            );
            assert!(
                failed_observations.last().unwrap().file.is_none(),
                "lost reply clears file without counting unacknowledged bytes"
            );
            assert_eq!(*writes.lock().unwrap(), [524_288, 524_288]);
            assert!(
                !engine
                    .load_manifest(&set.id)
                    .unwrap()
                    .entries
                    .contains_key("large.bin")
            );
            let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
            assert!(
                read_remote_manifest(
                    &client,
                    &manifest_resource(&set.id),
                    &entries_resource(&set.id),
                    &engine.config_root,
                )
                .await
                .unwrap()
                .entries
                .is_empty()
            );
            let scanned = scan_directory(
                &storage::directory(folder.path(), false).unwrap(),
                &engine.config.device_id,
            )
            .unwrap();
            let pending = &scanned.entries["large.bin"];
            for index in 0..2 {
                assert_eq!(
                    client
                        .file_get(
                            &files_resource(&set.id),
                            &chunk_path("large.bin", pending, index),
                        )
                        .await
                        .unwrap()
                        .unwrap(),
                    bytes[index as usize * 524_288..(index as usize + 1) * 524_288]
                );
            }
            let expected = engine
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut cancelled_observations = Vec::new();
            let mut callback = |value| cancelled_observations.push(value);
            let mut cancelled =
                Box::pin(engine.sync_expected_observed_files(&expected, &mut callback));
            tokio::select! {
                result = &mut cancelled => panic!("held reply must keep original sync pending: {result:?}"),
                reached = &mut reached_reply => reached.expect("actual Provider committed held chunk"),
            }
            drop(cancelled);
            // Release the original request handler even if a later assertion fails;
            // cancellation never creates a second write or a replacement owner.
            release_reply.send(()).expect("release original held reply");
            completed_reply.await.expect("original handler resumed");
            let cancelled_files: Vec<_> = cancelled_observations
                .iter()
                .filter_map(|value| value.file.as_ref())
                .collect();
            assert_eq!(
                cancelled_files
                    .iter()
                    .map(|file| file.observed_bytes)
                    .collect::<Vec<_>>(),
                [0]
            );
            assert!(
                cancelled_observations
                    .iter()
                    .all(|value| value.progress.completed_changes == 0)
            );
            assert!(
                cancelled_observations.last().unwrap().file.is_none(),
                "dropping the actual rich sync future clears its live file before a held reply can count"
            );
            assert!(
                !engine
                    .load_manifest(&set.id)
                    .unwrap()
                    .entries
                    .contains_key("large.bin")
            );
            assert!(
                read_remote_manifest(
                    &client,
                    &manifest_resource(&set.id),
                    &entries_resource(&set.id),
                    &engine.config_root
                )
                .await
                .unwrap()
                .entries
                .is_empty()
            );
            assert_eq!(*writes.lock().unwrap(), [524_288, 524_288, 524_288]);
            drop(engine);
            let mut reopened =
                SyncEngine::open_with_endpoint(config.path().to_owned(), endpoint.clone()).unwrap();
            let expected = reopened
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut successful_observations = Vec::new();
            assert_eq!(
                reopened
                    .sync_expected_observed_files(&expected, &mut |value| successful_observations
                        .push(value))
                    .await
                    .unwrap()
                    .uploaded,
                1
            );
            let successful_progress: Vec<_> = successful_observations
                .iter()
                .map(|value| value.progress)
                .collect();
            assert_eq!(
                successful_progress.last(),
                Some(&SyncProgress {
                    phase: SyncPhase::Finalizing,
                    completed_changes: 1,
                    planned_changes: Some(1),
                }),
                "handled payloads still require final durable bookkeeping"
            );
            assert!(
                successful_progress
                    .windows(2)
                    .all(|pair| pair[0].completed_changes <= pair[1].completed_changes)
            );
            let successful_files: Vec<_> = successful_observations
                .iter()
                .filter_map(|value| value.file.as_ref())
                .collect();
            assert_eq!(
                successful_files
                    .iter()
                    .map(|file| file.observed_bytes)
                    .collect::<Vec<_>>(),
                [0, 524_288, 1_048_576, bytes.len() as u64],
                "retry starts at zero and never accumulates the lost attempt"
            );
            assert!(successful_observations.last().unwrap().file.is_none());
            assert_eq!(
                *writes.lock().unwrap(),
                [524_288, 524_288, 524_288, 524_288, 524_288, 17]
            );
            let published = reopened.load_manifest(&set.id).unwrap();
            assert_eq!(published.entries["large.bin"].chunks, 3);
            assert_eq!(published.entries["large.bin"].content_hash, digest(&bytes));
            assert_eq!(
                entry_chunk_size(&published.entries["large.bin"]).unwrap(),
                524_288
            );
            let expected = reopened
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut unchanged_progress = Vec::new();
            assert_eq!(
                reopened
                    .sync_expected_observed(&expected, &mut |value| unchanged_progress.push(value))
                    .await
                    .unwrap()
                    .changed(),
                0
            );
            assert_eq!(
                unchanged_progress.last(),
                Some(&SyncProgress {
                    phase: SyncPhase::Finalizing,
                    completed_changes: 0,
                    planned_changes: Some(0),
                })
            );
            assert_eq!(writes.lock().unwrap().len(), 6);
            assert!(!std::fs::read_dir(config.path()).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".centeralsync-")
            }));
            let reader_config = tempfile::tempdir().unwrap();
            let reader_folder = tempfile::tempdir().unwrap();
            let mut reader =
                SyncEngine::open_with_endpoint(reader_config.path().to_owned(), endpoint).unwrap();
            reader
                .attach_set(
                    set.id.clone(),
                    "Retry",
                    reader_folder.path().to_owned(),
                    vec![],
                )
                .unwrap();
            confirm_fixture_set(&mut reader, &set.id).await;
            let expected = reader
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut received_observations = Vec::new();
            assert_eq!(
                reader
                    .sync_expected_observed_files(&expected, &mut |value| received_observations
                        .push(value))
                    .await
                    .unwrap()
                    .downloaded,
                1
            );
            let received_progress: Vec<_> = received_observations
                .iter()
                .map(|value| value.progress)
                .collect();
            assert!(received_progress.iter().any(|value| value.phase == SyncPhase::Applying && value.completed_changes == 1));
            let received_files: Vec<_> = received_observations
                .iter()
                .filter_map(|value| value.file.as_ref())
                .collect();
            assert_eq!(
                received_files
                    .iter()
                    .map(|file| file.observed_bytes)
                    .collect::<Vec<_>>(),
                [0, 524_288, 1_048_576, bytes.len() as u64]
            );
            assert!(
                received_files
                    .iter()
                    .all(|file| file.direction == SyncFileDirection::Download)
            );
            assert!(
                received_observations
                    .iter()
                    .any(|value| value.progress.phase == SyncPhase::Applying
                        && value.progress.completed_changes == 0
                        && value.file.is_none()),
                "verification/publication follows staged payload, before the successful file count"
            );
            assert!(received_observations.last().unwrap().file.is_none());
            assert_eq!(
                std::fs::read(reader_folder.path().join("large.bin")).unwrap(),
                bytes
            );
            std::fs::remove_file(folder.path().join("large.bin")).unwrap();
            let expected = reopened
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut tombstone_progress = Vec::new();
            reopened
                .sync_expected_observed(&expected, &mut |value| tombstone_progress.push(value))
                .await
                .unwrap();
            assert_eq!(
                tombstone_progress.last(),
                Some(&SyncProgress {
                    phase: SyncPhase::Finalizing,
                    completed_changes: 0,
                    planned_changes: Some(0),
                }),
                "outgoing tombstone publication is finalization, not a claimed remote deletion"
            );
            let expected = reader
                .sets()
                .iter()
                .find(|row| row.id == set.id)
                .unwrap()
                .clone();
            let mut removal_progress = Vec::new();
            reader
                .sync_expected_observed(&expected, &mut |value| removal_progress.push(value))
                .await
                .unwrap();
            assert!(removal_progress.iter().any(|value| value.phase == SyncPhase::Applying && value.completed_changes == 1));
            assert!(!reader_folder.path().join("large.bin").exists());
            assert!(reader.load_manifest(&set.id).unwrap().entries["large.bin"].deleted);
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), &mut exercise).await;
        if outcome.is_err() {
            exercise.abort();
            let _ = exercise.await;
        }
        let _ = stop.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        outcome
            .expect("owned upload exercise timed out")
            .expect("owned upload exercise failed");
        shutdown
            .expect("owned Provider server did not stop")
            .expect("owned Provider server failed")
            .expect("owned Provider returned an error");
        assert!(!endpoint_check.exists());
    }

    #[tokio::test]
    async fn two_clients_upload_attach_modify_and_delete_through_centeral() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());

        let first_config = tempfile::tempdir().unwrap();
        let first_folder = tempfile::tempdir().unwrap();
        std::fs::write(first_folder.path().join("note.txt"), b"first").unwrap();
        let large = (0..(FILE_CHUNK_SIZE * 2 + 17))
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(first_folder.path().join("large.bin"), &large).unwrap();
        let mut first =
            SyncEngine::open_with_endpoint(first_config.path().to_path_buf(), endpoint.clone())
                .unwrap();
        let set = first
            .add_set("Notes", first_folder.path().to_path_buf(), Vec::new())
            .unwrap();
        // Seed the exact old format, including chunks too large for Android
        // Binder's JSON transport. New engines must still read it unchanged.
        let legacy = vec![173u8; LEGACY_CHUNK_SIZE as usize * 2 + 17];
        let mut legacy_entry = valid_entry(&legacy, 1, "a");
        legacy_entry.object_key = None;
        legacy_entry.chunks = chunk_count(legacy.len() as u64, LEGACY_CHUNK_SIZE).unwrap();
        let legacy_client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        register(&legacy_client).await.unwrap();
        legacy_client
            .register_resource(
                &files_resource(&set.id),
                "legacy files",
                ResourceKind::Hyperdrive,
                resource_metadata(&set),
            )
            .await
            .unwrap();
        legacy_client
            .register_resource(
                &manifest_resource(&set.id),
                "legacy manifest",
                ResourceKind::KeyValue,
                resource_metadata(&set),
            )
            .await
            .unwrap();
        for (index, chunk) in legacy.chunks(LEGACY_CHUNK_SIZE as usize).enumerate() {
            legacy_client
                .file_put(
                    &files_resource(&set.id),
                    &chunk_path("legacy.bin", &legacy_entry, index as u32),
                    chunk.to_vec(),
                )
                .await
                .unwrap();
        }
        // Explicit 32 KiB objects from Android remain authoritative even though
        // a new desktop scan prefers 512 KiB for newly published revisions.
        let mut android = (0..(CHUNK_SIZE * 2 + 17))
            .map(|index| (index % 239) as u8)
            .collect::<Vec<_>>();
        let android_entry = valid_entry(&android, 1, "a");
        assert_eq!(entry_chunk_size(&android_entry).unwrap(), 32_768);
        for (index, chunk) in android.chunks(CHUNK_SIZE).enumerate() {
            legacy_client
                .file_put(
                    &files_resource(&set.id),
                    &chunk_path("android.bin", &android_entry, index as u32),
                    chunk.to_vec(),
                )
                .await
                .unwrap();
        }
        let legacy_manifest = Manifest {
            entries: BTreeMap::from([
                ("legacy.bin".into(), legacy_entry.clone()),
                ("android.bin".into(), android_entry.clone()),
            ]),
        };
        legacy_client
            .kv_put(&manifest_resource(&set.id), MANIFEST_KEY, {
                // Legal JSON whitespace forces multi-page acquisition while
                // retaining the original legacy manifest and file count.
                let mut bytes = vec![b' '; CHUNK_SIZE + 1];
                bytes.extend(serde_json::to_vec(&legacy_manifest).unwrap());
                bytes
            })
            .await
            .unwrap();
        confirm_fixture_set(&mut first, &set.id).await;
        let uploaded = first.sync(&set.id).await.unwrap();
        assert_eq!(uploaded.uploaded, 2);
        assert_eq!(uploaded.downloaded, 2);
        assert_eq!(
            std::fs::read(first_folder.path().join("legacy.bin")).unwrap(),
            legacy
        );

        let second_config = tempfile::tempdir().unwrap();
        let second_folder = tempfile::tempdir().unwrap();
        let mut second =
            SyncEngine::open_with_endpoint(second_config.path().to_path_buf(), endpoint.clone())
                .unwrap();
        assert_eq!(second.available_sets().await.unwrap()[0].id, set.id);
        second
            .attach_set(
                set.id.clone(),
                "Notes",
                second_folder.path().to_path_buf(),
                Vec::new(),
            )
            .unwrap();
        confirm_fixture_set(&mut second, &set.id).await;
        let downloaded = second.sync(&set.id).await.unwrap();
        assert_eq!(downloaded.downloaded, 4);
        assert_eq!(
            std::fs::read(second_folder.path().join("legacy.bin")).unwrap(),
            legacy
        );
        assert_eq!(
            std::fs::read(second_folder.path().join("note.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(second_folder.path().join("large.bin")).unwrap(),
            large
        );

        // A normal detach keeps the files. Reattaching equal bytes must adopt
        // the remote revision, including legacy chunk metadata, without uploads.
        let remote_before = read_remote_manifest(
            &legacy_client,
            &manifest_resource(&set.id),
            &entries_resource(&set.id),
            &second.config_root,
        )
        .await
        .unwrap();
        assert_eq!(remote_before.entries["large.bin"].chunks, 3);
        assert_eq!(
            entry_chunk_size(&remote_before.entries["large.bin"]).unwrap(),
            524_288
        );
        assert_eq!(remote_before.entries["legacy.bin"], legacy_entry);
        assert_eq!(remote_before.entries["android.bin"], android_entry);
        let records_before = legacy_client
            .log_read(&entries_resource(&set.id), 0, 100)
            .await
            .unwrap();
        let local_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(42);
        for name in ["note.txt", "large.bin", "legacy.bin", "android.bin"] {
            assert_ne!(remote_before.entries[name].modified_ms, 42_000);
            std::fs::OpenOptions::new()
                .write(true)
                .open(second_folder.path().join(name))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(local_time))
                .unwrap();
        }
        second.remove_set(&set.id).unwrap();
        second
            .attach_set(
                set.id.clone(),
                "Notes",
                second_folder.path().to_path_buf(),
                Vec::new(),
            )
            .unwrap();
        confirm_fixture_set(&mut second, &set.id).await;
        for _ in 0..2 {
            let report = second.sync(&set.id).await.unwrap();
            assert_eq!(report.changed(), 0);
            assert_eq!(report.conflicts, 0);
            assert!(report.preserved_local.is_empty());
            assert_eq!(second.load_manifest(&set.id).unwrap(), remote_before);
            assert_eq!(
                legacy_client
                    .log_read(&entries_resource(&set.id), 0, 100)
                    .await
                    .unwrap(),
                records_before
            );
            for (name, bytes) in [
                ("note.txt", b"first".as_slice()),
                ("large.bin", large.as_slice()),
                ("legacy.bin", legacy.as_slice()),
                ("android.bin", android.as_slice()),
            ] {
                let path = second_folder.path().join(name);
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                assert_eq!(
                    std::fs::metadata(path).unwrap().modified().unwrap(),
                    local_time
                );
            }
        }

        // Editing an imported 32 KiB file publishes a new 512 KiB object;
        // unchanged files above kept their exact metadata and appended no records.
        android[0] ^= 1;
        std::fs::write(first_folder.path().join("android.bin"), &android).unwrap();
        assert_eq!(first.sync(&set.id).await.unwrap().uploaded, 1);
        let edited_android = first.load_manifest(&set.id).unwrap().entries["android.bin"].clone();
        assert_eq!(entry_chunk_size(&edited_android).unwrap(), 524_288);
        assert_eq!(edited_android.chunks, 1);
        assert_eq!(second.sync(&set.id).await.unwrap().downloaded, 1);
        assert_eq!(
            std::fs::read(second_folder.path().join("android.bin")).unwrap(),
            android
        );
        assert!(
            legacy_client
                .file_get(
                    &files_resource(&set.id),
                    &chunk_path("android.bin", &android_entry, 0),
                )
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(first_folder.path().join("android.bin")).unwrap();
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert!(!second_folder.path().join("android.bin").exists());
        assert!(second.load_manifest(&set.id).unwrap().entries["android.bin"].deleted);

        // Neither length nor modification time may hide changed file contents.
        // Exercise the same byte contract in both directions through the real Provider.
        let replace_same_length = |folder: &std::path::Path, bytes: &[u8]| {
            let path = folder.join("note.txt");
            let before = std::fs::metadata(&path).unwrap();
            let modified = before.modified().unwrap();
            assert_eq!(bytes.len() as u64, before.len());
            std::fs::write(&path, bytes).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after.modified().unwrap(), modified);
        };
        replace_same_length(second_folder.path(), b"other");
        assert_eq!(second.sync(&set.id).await.unwrap().uploaded, 1);
        assert_eq!(first.sync(&set.id).await.unwrap().downloaded, 1);
        assert_eq!(
            std::fs::read(first_folder.path().join("note.txt")).unwrap(),
            b"other"
        );

        replace_same_length(first_folder.path(), b"final");
        assert_eq!(first.sync(&set.id).await.unwrap().uploaded, 1);
        assert_eq!(second.sync(&set.id).await.unwrap().downloaded, 1);
        for folder in [first_folder.path(), second_folder.path()] {
            assert_eq!(std::fs::read(folder.join("note.txt")).unwrap(), b"final");
        }

        std::fs::remove_file(first_folder.path().join("note.txt")).unwrap();
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert!(!second_folder.path().join("note.txt").exists());
        assert!(
            legacy_client
                .file_get(
                    &files_resource(&set.id),
                    &chunk_path("legacy.bin", &legacy_entry, 0)
                )
                .await
                .unwrap()
                .is_some()
        );
        // Unchanged passes append no new metadata records.
        let before = legacy_client
            .log_read(&entries_resource(&set.id), 0, 100)
            .await
            .unwrap()
            .len();
        assert_eq!(first.sync(&set.id).await.unwrap().changed(), 0);
        assert_eq!(second.sync(&set.id).await.unwrap().changed(), 0);
        assert_eq!(
            legacy_client
                .log_read(&entries_resource(&set.id), 0, 100)
                .await
                .unwrap()
                .len(),
            before
        );
        for folder in [first_folder.path(), second_folder.path()] {
            assert!(!folder.join("note.txt").exists());
            assert_eq!(std::fs::read(folder.join("large.bin")).unwrap(), large);
            assert_eq!(std::fs::read(folder.join("legacy.bin")).unwrap(), legacy);
        }
        server_task.abort();
    }

    #[tokio::test]
    async fn stale_publishers_keep_distinct_paths_when_one_goes_offline() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let writer_a = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        let writer_b = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        register(&writer_a).await.unwrap();
        register(&writer_b).await.unwrap();
        let config = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut engine =
            SyncEngine::open_with_endpoint(config.path().to_owned(), endpoint.clone()).unwrap();
        let set = engine
            .add_set("concurrent", folder.path().to_owned(), vec![])
            .unwrap();
        confirm_fixture_set(&mut engine, &set.id).await;
        engine.sync(&set.id).await.unwrap();
        // Both writers publish from the same empty baseline. The payload writes
        // finish first; neither writer depends on the other being online later.
        let a = valid_entry(b"from a", 10, "a");
        let b = valid_entry(b"from b", 10, "b");
        writer_a
            .file_put(
                &files_resource(&set.id),
                &chunk_path("a.txt", &a, 0),
                b"from a".to_vec(),
            )
            .await
            .unwrap();
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("b.txt", &b, 0),
                b"from b".to_vec(),
            )
            .await
            .unwrap();
        let a_record = serde_json::to_vec(&EntryRecord {
            path: "a.txt".into(),
            entry: a.clone(),
        })
        .unwrap();
        let b_record = serde_json::to_vec(&EntryRecord {
            path: "b.txt".into(),
            entry: b.clone(),
        })
        .unwrap();
        let entries_id = entries_resource(&set.id);
        let (left, right) = tokio::join!(
            writer_a.log_append(&entries_id, a_record),
            writer_b.log_append(&entries_id, b_record)
        );
        left.unwrap();
        right.unwrap();
        drop(writer_a);
        engine.sync(&set.id).await.unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("a.txt")).unwrap(),
            b"from a"
        );
        assert_eq!(
            std::fs::read(folder.path().join("b.txt")).unwrap(),
            b"from b"
        );
        // Same-path records converge independently of append arrival order.
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("shared.txt", &a, 0),
                b"from a".to_vec(),
            )
            .await
            .unwrap();
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("shared.txt", &b, 0),
                b"from b".to_vec(),
            )
            .await
            .unwrap();
        for entry in [&b, &a] {
            writer_b
                .log_append(
                    &entries_id,
                    serde_json::to_vec(&EntryRecord {
                        path: "shared.txt".into(),
                        entry: entry.clone(),
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
        }
        engine.sync(&set.id).await.unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("shared.txt")).unwrap(),
            b"from b"
        );
        server_task.abort();
    }

    #[test]
    fn reattachment_clears_only_unowned_metadata_and_stops_on_cleanup_failure() {
        let config = tempfile::tempdir().unwrap();
        let old_folder = tempfile::tempdir().unwrap();
        let new_folder = tempfile::tempdir().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let old_path = old_folder.path().canonicalize().unwrap();
        let new_path = new_folder.path().canonicalize().unwrap();
        std::fs::create_dir(old_path.join("Docs")).unwrap();
        std::fs::write(old_path.join("Docs/a.txt"), b"old visible bytes").unwrap();
        let retained = old_path.join("Docs/.centeralsync-recovery-owned/a.txt");
        std::fs::create_dir(retained.parent().unwrap()).unwrap();
        std::fs::write(&retained, b"retained prior bytes").unwrap();
        let mut engine = SyncEngine::open(config_path.clone()).unwrap();
        let set = engine
            .add_set("old root", old_path.clone(), Vec::new())
            .unwrap();
        let state = engine.state_dir().unwrap();
        let root = storage::directory(&old_path, false).unwrap();
        let baseline = scan_directory(&root, &engine.config.device_id).unwrap();
        engine.save_manifest(&set.id, &baseline).unwrap();
        let recase_name = format!("recase-{}.json", set.id);
        let journal =
            recase::Journal::begin(&root, &state, &recase_name, "Docs".into(), "docs".into())
                .unwrap();
        // A valid root-bound retry record with no file mutation is enough to
        // prove that attachment never inherits another root's recovery state.
        let mut progress = applied::Progress::open(&state, &set.id, &root, &baseline).unwrap();
        progress.rewrite_preserved(&journal).unwrap();
        drop(progress);
        let names = [
            format!("{}.json", set.id),
            recase_name.clone(),
            format!("applied-{}.json", set.id),
        ];
        let original = names
            .iter()
            .map(|name| storage::read_optional(&state, name).unwrap().unwrap())
            .collect::<Vec<_>>();
        let same = engine
            .attach_set(set.id.clone(), "duplicate", new_path.clone(), Vec::new())
            .unwrap();
        assert_eq!(same.local_root, old_path);
        for (name, bytes) in names.iter().zip(&original) {
            assert_eq!(
                storage::read_optional(&state, name).unwrap().as_ref(),
                Some(bytes)
            );
        }
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            engine.config.sets.clear();
            engine.persist_config().unwrap();
        }
        // An owned directory at a metadata filename supplies a real cleanup
        // error without permissions, fault injection, or touching either root.
        storage::remove(&state, &recase_name).unwrap();
        state.create_dir(&recase_name).unwrap();
        let obstruction = config_path
            .join("state")
            .join(&recase_name)
            .join("keep.txt");
        std::fs::write(&obstruction, b"keep obstruction").unwrap();
        assert!(
            engine
                .attach_set(set.id.clone(), "new root", new_path.clone(), Vec::new())
                .is_err()
        );
        assert!(
            SyncEngine::open(config_path.clone())
                .unwrap()
                .sets()
                .is_empty()
        );
        assert_eq!(std::fs::read(&obstruction).unwrap(), b"keep obstruction");
        assert_eq!(
            storage::read_optional(&state, &names[2]).unwrap().as_ref(),
            Some(&original[2])
        );
        std::fs::remove_file(&obstruction).unwrap();
        state.remove_dir(&recase_name).unwrap();
        storage::atomic_write(&state, &recase_name, &original[1]).unwrap();
        engine
            .attach_set(set.id.clone(), "new root", new_path.clone(), Vec::new())
            .unwrap();
        for name in &names {
            assert!(storage::read_optional(&state, name).unwrap().is_none());
        }
        let saved = SyncEngine::open(config_path).unwrap();
        assert_eq!(saved.sets().len(), 1);
        assert_eq!(saved.sets()[0].local_root, new_path);
        assert_eq!(
            std::fs::read(old_path.join("Docs/a.txt")).unwrap(),
            b"old visible bytes"
        );
        assert_eq!(std::fs::read(retained).unwrap(), b"retained prior bytes");
        assert!(old_path.join("Docs").is_dir());
        assert!(!new_path.join("Docs").exists());
        assert!(!old_path.join(&journal.temporary).exists());
    }
}

#[cfg(test)]
mod entry_record_validation {
    use super::*;

    // Frozen from primary lib.rs SHA-256
    // 1bf5552c9cf91062eee0af0fec6ea68e65d2163174945900e1b1a29b453819c4.
    // Keep the original metadata checks inline, independent of the candidate helper.
    fn original_validate_manifest(manifest: &Manifest) -> Result<()> {
        recase::parent_spellings(manifest)?;
        let mut live_names = BTreeSet::new();
        for (path, entry) in &manifest.entries {
            validate_path(path)?;
            // Rename history may retain several deleted spellings, but only one
            // live entry may own a portable filesystem identity.
            if !entry.deleted && !live_names.insert(portable_identity(path)) {
                return Err(Error::UnsafePath(format!("case-colliding paths: {path}")));
            }
            if entry.origin.is_empty()
                || entry.origin.len() > 128
                || !entry
                    .origin
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
                || entry.modified_ms > i64::MAX as u64
                || entry.size > i64::MAX as u64
            {
                return Err(Error::Centeral(format!("invalid metadata for {path}")));
            }
            if entry.deleted {
                if !entry.content_hash.is_empty()
                    || entry.size != 0
                    || entry.chunks != 0
                    || entry.object_key.is_some()
                {
                    return Err(Error::Centeral(format!(
                        "invalid deletion metadata for {path}"
                    )));
                }
            } else if !is_hex(&entry.content_hash, 64)
                || entry.chunks != chunk_count(entry.size, entry_chunk_size(entry)?)?
            {
                return Err(Error::Centeral(format!("invalid file metadata for {path}")));
            }
        }
        // All entries passed validation; reuse the complete normalized live-name
        // index for hierarchy checks without changing their position in the order.
        for path in &live_names {
            let mut prefix = path.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                if live_names.contains(parent) {
                    return Err(Error::UnsafePath(format!(
                        "file and directory collide: {path}"
                    )));
                }
                prefix = parent;
            }
        }
        Ok(())
    }

    fn original_apply_record(manifest: &mut Manifest, bytes: &[u8]) -> Result<()> {
        let record: EntryRecord = serde_json::from_slice(bytes)?;
        original_validate_manifest(&Manifest {
            entries: BTreeMap::from([(record.path.clone(), record.entry.clone())]),
        })?;
        let winner = newest(
            manifest.entries.get(&record.path).cloned(),
            Some(record.entry),
        )
        .expect("entry record always has a winner");
        manifest.entries.insert(record.path, winner);
        Ok(())
    }

    fn live() -> ManifestEntry {
        ManifestEntry {
            content_hash: "a".repeat(64),
            size: CHUNK_SIZE as u64 + 1,
            modified_ms: 10,
            deleted: false,
            origin: "a".into(),
            chunks: 2,
            object_key: Some(format!("{}-{CHUNK_SIZE}", "a".repeat(64))),
        }
    }

    fn deleted() -> ManifestEntry {
        ManifestEntry {
            content_hash: String::new(),
            size: 0,
            deleted: true,
            chunks: 0,
            object_key: None,
            ..live()
        }
    }

    fn manifest(rows: &[(&str, ManifestEntry)]) -> Manifest {
        Manifest {
            entries: rows
                .iter()
                .map(|(path, entry)| ((*path).into(), entry.clone()))
                .collect(),
        }
    }

    fn record(path: &str, entry: &ManifestEntry) -> Vec<u8> {
        serde_json::to_vec(&EntryRecord {
            path: path.into(),
            entry: entry.clone(),
        })
        .unwrap()
    }

    fn same_result(actual: &Result<()>, expected: &Result<()>) {
        assert_eq!(
            actual.is_ok(),
            expected.is_ok(),
            "{actual:?} / {expected:?}"
        );
        if let (Err(actual), Err(expected)) = (actual, expected) {
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(expected)
            );
            assert_eq!(actual.to_string(), expected.to_string());
        }
    }

    fn compare_record(current: &mut Manifest, bytes: &[u8]) -> Result<()> {
        let before = current.clone();
        let mut reference = before.clone();
        let actual = apply_record(current, bytes);
        let expected = original_apply_record(&mut reference, bytes);
        same_result(&actual, &expected);
        assert_eq!(*current, reference);
        if actual.is_err() {
            assert_eq!(*current, before);
        }
        actual
    }

    fn paths() -> Vec<String> {
        let mut paths: Vec<_> = [
            "note.txt",
            "Docs/a/b.txt",
            "Café/Cafe\u{301}/note",
            "Σ/ΟΣ/ς/σ",
            "İ/ı/I/i",
            "\u{212b}/\u{212a}/Å/Å",
            "\u{0340}/\u{0300}/a",
            "한/한/한글",
            "x\u{ff0f}y/∕/⁄/a",
            "a/\u{200d}/\u{feff}/b",
            "",
            "/",
            "//",
            "///",
            "/note",
            "note/",
            "a//b",
            "a///b//",
            ".",
            "..",
            "a/./b",
            "a/../b",
            "a./b",
            "a /b",
            "a\u{0000}/b",
            "a/\u{0085}/b",
            "a\\b/c",
            "a:b/c",
            "CON/a",
            "x/LPT²/a",
            "x/.centeralsync-state/a",
            "x/.CENTERALSYNC/a",
            "a?/b",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        paths.extend([
            "x".repeat(256),
            "x".repeat(4096),
            "x".repeat(4097),
            format!("{}/a", "é".repeat(2047)),
            format!("{}/a", "é".repeat(2048)),
            format!("{}leaf", "a/".repeat(64)),
        ]);
        paths
    }

    fn entries() -> Vec<ManifestEntry> {
        let live = live();
        let deleted = deleted();
        let mut entries = vec![
            live.clone(),
            deleted.clone(),
            ManifestEntry {
                size: 0,
                chunks: 1,
                ..live.clone()
            },
            ManifestEntry {
                chunks: 1,
                object_key: None,
                ..live.clone()
            },
            ManifestEntry {
                chunks: 1,
                object_key: Some(format!("{}-524288", live.content_hash)),
                ..live.clone()
            },
        ];
        for origin in [
            "".into(),
            "-".into(),
            "A-F".into(),
            "a".repeat(128),
            "a".repeat(129),
            "g".into(),
            "é".into(),
        ] {
            entries.push(ManifestEntry {
                origin: origin.clone(),
                ..live.clone()
            });
            entries.push(ManifestEntry {
                origin,
                ..deleted.clone()
            });
        }
        for modified_ms in [0, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            entries.push(ManifestEntry {
                modified_ms,
                ..live.clone()
            });
            entries.push(ManifestEntry {
                modified_ms,
                ..deleted.clone()
            });
        }
        for hash in [
            String::new(),
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "z".repeat(64),
        ] {
            entries.push(ManifestEntry {
                content_hash: hash,
                ..live.clone()
            });
        }
        for object_key in [
            "",
            "invalid",
            "a-32768",
            &format!("{}-0", live.content_hash),
            &format!("{}-32768-extra", live.content_hash),
            &format!("{}-32768", "b".repeat(64)),
        ] {
            entries.push(ManifestEntry {
                object_key: Some(object_key.into()),
                ..live.clone()
            });
        }
        for chunks in [0, 1, 3, i32::MAX as u32, u32::MAX] {
            entries.push(ManifestEntry {
                chunks,
                ..live.clone()
            });
        }
        for size in [
            i32::MAX as u64 * CHUNK_SIZE as u64,
            i32::MAX as u64 * CHUNK_SIZE as u64 + 1,
            i64::MAX as u64,
            i64::MAX as u64 + 1,
        ] {
            entries.push(ManifestEntry {
                size,
                chunks: i32::MAX as u32,
                ..live.clone()
            });
        }
        entries.extend([
            ManifestEntry {
                content_hash: "a".repeat(64),
                ..deleted.clone()
            },
            ManifestEntry {
                size: 1,
                ..deleted.clone()
            },
            ManifestEntry {
                chunks: 1,
                ..deleted.clone()
            },
            ManifestEntry {
                object_key: Some("invalid".into()),
                ..deleted
            },
        ]);
        entries
    }

    #[test]
    fn singleton_ancestor_checks_are_vacuous_including_invalid_paths() {
        for path in paths() {
            let one = manifest(&[(&path, live())]);
            let parents = recase::parent_spellings(&one).unwrap();
            let mut expected = BTreeMap::new();
            let mut prefix = path.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                let key = portable_identity(parent);
                assert_eq!(
                    key.matches('/').count(),
                    parent.matches('/').count(),
                    "{path:?}"
                );
                assert!(expected.insert(key, parent).is_none(), "{path:?}");
                prefix = parent;
            }
            assert_eq!(parents, expected, "{path:?}");
            let live_name = portable_identity(&path);
            let mut prefix = live_name.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                assert_ne!(parent, live_name, "{path:?}");
                prefix = parent;
            }
            assert!(
                recase::parent_spellings(&manifest(&[(&path, deleted())]))
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn singleton_records_match_original_across_paths_metadata_and_obsolete_revisions() {
        for path in paths() {
            for entry in entries() {
                let singleton = manifest(&[(&path, entry.clone())]);
                same_result(
                    &validate_manifest(&singleton),
                    &original_validate_manifest(&singleton),
                );
                for old_revision in [0, i64::MAX as u64] {
                    let mut current = manifest(&[
                        ("untouched.txt", live()),
                        (
                            &path,
                            ManifestEntry {
                                modified_ms: old_revision,
                                ..live()
                            },
                        ),
                    ]);
                    let expected = original_validate_manifest(&singleton);
                    let actual = compare_record(&mut current, &record(&path, &entry));
                    same_result(&actual, &expected);
                }
            }
        }
    }

    #[test]
    fn invalid_record_error_precedence_is_preserved_before_winner_selection() {
        let bad = ManifestEntry {
            origin: String::new(),
            object_key: Some("bad".into()),
            ..live()
        };
        let cases = [
            ("a//b", bad.clone(), Error::UnsafePath("a//b".into())),
            (
                "file",
                bad,
                Error::Centeral("invalid metadata for file".into()),
            ),
            (
                "file",
                ManifestEntry {
                    modified_ms: i64::MAX as u64 + 1,
                    content_hash: String::new(),
                    ..live()
                },
                Error::Centeral("invalid metadata for file".into()),
            ),
            (
                "file",
                ManifestEntry {
                    content_hash: "z".repeat(64),
                    object_key: Some("bad".into()),
                    ..live()
                },
                Error::Centeral("invalid file metadata for file".into()),
            ),
            (
                "file",
                ManifestEntry {
                    chunks: 0,
                    object_key: Some("bad".into()),
                    ..live()
                },
                Error::Centeral("invalid object key".into()),
            ),
            (
                "file",
                ManifestEntry {
                    size: i32::MAX as u64 * CHUNK_SIZE as u64 + 1,
                    ..live()
                },
                Error::Centeral("file exceeds supported chunk count".into()),
            ),
            (
                "file",
                ManifestEntry {
                    chunks: 0,
                    ..live()
                },
                Error::Centeral("invalid file metadata for file".into()),
            ),
            (
                "file",
                ManifestEntry {
                    origin: String::new(),
                    deleted: true,
                    ..live()
                },
                Error::Centeral("invalid metadata for file".into()),
            ),
            (
                "file",
                ManifestEntry {
                    object_key: Some("bad".into()),
                    ..deleted()
                },
                Error::Centeral("invalid deletion metadata for file".into()),
            ),
        ];
        for (path, incoming, expected) in cases {
            let mut current = manifest(&[
                ("untouched.txt", deleted()),
                (
                    path,
                    ManifestEntry {
                        modified_ms: i64::MAX as u64,
                        ..live()
                    },
                ),
            ]);
            same_result(
                &compare_record(&mut current, &record(path, &incoming)),
                &Err(expected),
            );
        }
    }

    #[test]
    fn full_manifest_collision_errors_keep_their_original_order() {
        let bad = ManifestEntry {
            origin: String::new(),
            ..live()
        };
        let cases = [
            (
                manifest(&[
                    ("0?", bad.clone()),
                    ("Docs/a", live()),
                    ("docs/b", bad.clone()),
                ]),
                "case-colliding directory paths: docs/b",
                true,
            ),
            (
                manifest(&[("Cafe\u{301}/a", live()), ("Café/b", bad.clone())]),
                "case-colliding directory paths: Café/b",
                true,
            ),
            (
                manifest(&[("A", live()), ("a", bad.clone())]),
                "case-colliding paths: a",
                true,
            ),
            (
                manifest(&[("Cafe\u{301}.txt", live()), ("Café.txt", bad.clone())]),
                "case-colliding paths: Café.txt",
                true,
            ),
            (
                manifest(&[("A", bad.clone()), ("a", live())]),
                "invalid metadata for A",
                false,
            ),
            (
                manifest(&[("a", live()), ("a/child", live()), ("z", bad.clone())]),
                "invalid metadata for z",
                false,
            ),
            (
                manifest(&[("a", live()), ("a/child", live())]),
                "file and directory collide: a/child",
                true,
            ),
            (
                manifest(&[("İ", live()), ("i\u{307}/child", live())]),
                "file and directory collide: i\u{307}/child",
                true,
            ),
            (
                manifest(&[("Σ", live()), ("σ/child", live())]),
                "file and directory collide: σ/child",
                true,
            ),
            (manifest(&[("a?", bad)]), "a?", true),
        ];
        for (manifest, message, unsafe_path) in cases {
            let actual = validate_manifest(&manifest);
            same_result(&actual, &original_validate_manifest(&manifest));
            let expected = if unsafe_path {
                Error::UnsafePath(message.into())
            } else {
                Error::Centeral(message.into())
            };
            same_result(&actual, &Err(expected));
        }
        for manifest in [
            manifest(&[("Docs/a", deleted()), ("docs/b", live())]),
            manifest(&[("A", deleted()), ("a", live())]),
            manifest(&[("a", live()), ("a/child", deleted())]),
            manifest(&[("A", deleted()), ("a", deleted())]),
            manifest(&[("Σ/İ/a", live()), ("Σ/İ/b", live())]),
            manifest(&[("Σ", live()), ("ς/child", live())]),
        ] {
            same_result(
                &validate_manifest(&manifest),
                &original_validate_manifest(&manifest),
            );
            validate_manifest(&manifest).unwrap();
        }
    }

    #[test]
    fn winner_order_replays_and_legacy_defaults_match_original() {
        let variants = [
            live(),
            deleted(),
            ManifestEntry {
                modified_ms: 9,
                ..live()
            },
            ManifestEntry {
                modified_ms: 11,
                ..live()
            },
            ManifestEntry {
                origin: "b".into(),
                ..live()
            },
            ManifestEntry {
                content_hash: "b".repeat(64),
                object_key: Some(format!("{}-{CHUNK_SIZE}", "b".repeat(64))),
                ..live()
            },
            ManifestEntry {
                size: CHUNK_SIZE as u64 + 2,
                ..live()
            },
            ManifestEntry {
                chunks: 1,
                object_key: None,
                ..live()
            },
            ManifestEntry {
                chunks: 1,
                object_key: Some(format!("{}-524288", "a".repeat(64))),
                ..live()
            },
        ];
        for first in &variants {
            for second in &variants {
                let mut current = manifest(&[("untouched", live())]);
                for incoming in [first, second, first, second] {
                    compare_record(&mut current, &record("Σ/Cafe\u{301}/note", incoming)).unwrap();
                }
                assert_eq!(
                    current.entries["Σ/Cafe\u{301}/note"],
                    newest(Some(first.clone()), Some(second.clone())).unwrap()
                );
            }
        }
        let mut legacy = serde_json::to_value(EntryRecord {
            path: "legacy".into(),
            entry: ManifestEntry {
                chunks: 1,
                object_key: None,
                ..live()
            },
        })
        .unwrap();
        let fields = legacy["entry"].as_object_mut().unwrap();
        fields.remove("chunks");
        fields.remove("object_key");
        let mut current = Manifest::default();
        compare_record(&mut current, &serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(current.entries["legacy"].chunks, 1);
        assert_eq!(current.entries["legacy"].object_key, None);
    }

    #[test]
    fn record_history_keeps_transient_collisions_and_long_names() {
        let live = live();
        let tombstone = ManifestEntry {
            modified_ms: 11,
            ..deleted()
        };
        let mut current = Manifest::default();
        for (path, entry, valid_prefix) in [
            ("Docs/a", &live, true),
            ("docs/b", &live, false),
            ("Docs/a", &tombstone, true),
            ("branch", &live, true),
            ("branch/child", &live, false),
            ("branch", &tombstone, true),
            ("Name", &live, true),
            ("name", &live, false),
            ("Name", &tombstone, true),
        ] {
            compare_record(&mut current, &record(path, entry)).unwrap();
            let actual = validate_manifest(&current);
            same_result(&actual, &original_validate_manifest(&current));
            assert_eq!(actual.is_ok(), valid_prefix, "{path}");
        }
        let long = "é".repeat(128);
        compare_record(&mut current, &record(&long, &live)).unwrap();
        validate_manifest(&current).unwrap();
        assert!(matches!(
            validate_live_path_lengths(&current),
            Err(Error::NameTooLong { .. })
        ));
        compare_record(&mut current, &record(&long, &tombstone)).unwrap();
        validate_manifest(&current).unwrap();
        validate_live_path_lengths(&current).unwrap();
    }

    #[test]
    fn malformed_record_errors_leave_the_manifest_unchanged() {
        let mut trailing = record("file", &live());
        trailing.extend_from_slice(b"{}");
        for bytes in [
            b"{".to_vec(),
            br#"{"path":"file"}"#.to_vec(),
            b"{\"path\":\"\xff\"}".to_vec(),
            trailing,
        ] {
            let mut current = manifest(&[("file", live()), ("untouched", deleted())]);
            assert!(matches!(
                compare_record(&mut current, &bytes),
                Err(Error::State(_))
            ));
        }
    }
}
