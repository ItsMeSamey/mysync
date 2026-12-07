//! Private managed registry. All paths are chosen by Centeral, never an SDK caller.
//! RootProof is supplied by the separately reviewed core capability module.
use super::{managed_state::Attachment, managed_store::StoreId};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use centeral::service::ManagedSyncCycleReceipt;
use centeral_sdk::managed_sync::{ManagedSyncMode, ManagedSyncRequestRecord, ManagedSyncStatus};
use centeralsync_core::{RootProof, RootSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const FILE: &str = "attachments.json";
const LIMIT: usize = 8 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 128;

/// Captured by Centeral's actual local review, never constructed from caller
/// metadata alone. The picker root is re-opened and checked before approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalReview {
    pub request: ManagedSyncRequestRecord,
    pub root: RootSnapshot,
    pub mode: centeralsync_core::SyncMode,
    pub caller_relinquished: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApproval {
    pub store_id: StoreId,
    pub review: LocalReview,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredAttachment {
    pub view: Attachment,
    pub store_id: StoreId,
    pub root: RootSnapshot,
    pub approval: ManagedSyncRequestRecord,
    /// Last exact record committed by the engine, distinct from a later paused
    /// or resumed service record. Only explicit review may rebind the engine.
    pub engine_approval: Option<ManagedSyncRequestRecord>,
    /// A write-ahead receipt: restart requires explicit review, never blind replay.
    pub in_flight: Option<ManagedSyncCycleReceipt>,
    /// Native completion was observed after real local closure and committed
    /// locally. Only the idempotent native acknowledgment remains.
    pub completed_cycle: Option<ManagedSyncCycleReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryData {
    version: u32,
    pub records: Vec<StoredAttachment>,
    pub approvals: Vec<PendingApproval>,
}

impl Default for RegistryData {
    fn default() -> Self {
        Self {
            version: 1,
            records: vec![],
            approvals: vec![],
        }
    }
}

impl RegistryData {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 || self.records.len() + self.approvals.len() > MAX_ATTACHMENTS {
            return Err("Managed folder registry version or capacity is unsupported".into());
        }
        let mut ids = BTreeSet::new();
        let mut requests = BTreeSet::new();
        for pending in &self.approvals {
            let request = &pending.review.request;
            if !ids.insert(pending.store_id.as_str().to_owned())
                || !requests.insert((
                    request.intent.expected_account.clone(),
                    request.app_id.clone(),
                    request.operation_id.clone(),
                ))
                || !request.operation_id.is_valid()
                || request.revision == 0
                || request.status != ManagedSyncStatus::Pending
                || request.attachment_id.is_some()
                || request.selected_mode.is_some()
                || !pending.review.caller_relinquished
                || !pending.review.root.selected_path().is_absolute()
            {
                return Err("Invalid saved managed approval reservation".into());
            }
            request
                .intent
                .validate_for(&request.app_id)
                .map_err(|e| e.to_string())?;
        }
        for item in &self.records {
            let row = &item.view;
            if !ids.insert(row.id.clone())
                || !requests.insert((
                    item.approval.intent.expected_account.clone(),
                    item.approval.app_id.clone(),
                    item.approval.operation_id.clone(),
                ))
                || row.id != item.store_id.as_str()
                || row.revision == 0
                || row.account_id.len() != 64
                || !row.account_id.bytes().all(|b| b.is_ascii_hexdigit())
                || row.application_id != item.approval.app_id
                || row.account_id != item.approval.intent.expected_account
                || row.sync_point_id != item.approval.intent.descriptor.set_id()
                || item.approval.attachment_id.as_deref() != Some(row.id.as_str())
                || item.approval.selected_mode != Some(sdk_mode(row.mode))
                || item.approval.revision != row.revision
                || !item.approval.operation_id.is_valid()
                || item.root.selected_path() != row.local_root
                || !row.local_root.is_absolute()
            {
                return Err("Managed folder registry contains an invalid binding".into());
            }
            item.approval
                .intent
                .validate_for(&row.application_id)
                .map_err(|e| e.to_string())?;
            let status_matches = match item.approval.status {
                ManagedSyncStatus::Approved => row.enabled && !row.stopped,
                ManagedSyncStatus::Paused => !row.enabled && !row.stopped,
                ManagedSyncStatus::Pausing
                | ManagedSyncStatus::Stopping
                | ManagedSyncStatus::NeedsReview => {
                    !row.enabled && !row.stopped && row.needs_review
                }
                ManagedSyncStatus::Stopped => !row.enabled && row.stopped,
                ManagedSyncStatus::Pending
                | ManagedSyncStatus::Declined
                | ManagedSyncStatus::Cancelled => false,
            };
            if !status_matches {
                return Err("Managed folder state disagrees with the saved approval status".into());
            }
            if row.last_completed_sync_ms == Some(0) {
                return Err("Managed folder completion timestamp is invalid".into());
            }
            if let Some(set) = &row.set {
                let engine_approval = item
                    .engine_approval
                    .as_ref()
                    .ok_or_else(|| "Managed engine approval is missing".to_string())?;
                if set.id != row.sync_point_id
                    || set.account_id.as_deref() != Some(row.account_id.as_str())
                    || set.local_root != row.local_root
                    || Some(sdk_mode(set.mode)) != engine_approval.selected_mode
                    || !set.group_ids.is_empty()
                    || set.resource_creation_pending
                {
                    return Err("Managed folder attachment configuration changed".into());
                }
            }
            if let Some(previous) = &item.engine_approval {
                if previous.app_id != item.approval.app_id
                    || previous.operation_id != item.approval.operation_id
                    || previous.intent != item.approval.intent
                    || previous.attachment_id != item.approval.attachment_id
                    || previous.revision > item.approval.revision
                {
                    return Err(
                        "Managed engine approval no longer matches its saved attachment".into(),
                    );
                }
                if item.approval.status == ManagedSyncStatus::Approved
                    && previous != &item.approval
                    && !row.needs_review
                {
                    return Err(
                        "Changed managed approval needs an explicit engine rebind review".into(),
                    );
                }
            }
            if item.in_flight.is_some() && !row.needs_review {
                return Err("Unfinished managed work must require review".into());
            }
            if row.stopped && item.in_flight.is_some() {
                return Err("A stopped managed folder still has unfinished work".into());
            }
            if item.in_flight.is_some() && item.completed_cycle.is_some() {
                return Err("Managed cycle has conflicting receipt phases".into());
            }
            if let Some(receipt) = &item.completed_cycle
                && (receipt.app_id != row.application_id
                    || receipt.account != row.account_id
                    || receipt.operation_id != item.approval.operation_id
                    || receipt.attachment_id != row.id
                    || receipt.approval_revision > row.revision
                    || receipt.selected_mode != sdk_mode(row.mode)
                    || !lower_hex(&receipt.nonce, 32)
                    || !lower_hex(&receipt.provider_instance, 32)
                    || !row.needs_review)
            {
                return Err("Completed managed receipt does not match its local record".into());
            }
            if let Some(receipt) = &item.in_flight
                && (receipt.app_id != row.application_id
                    || receipt.account != row.account_id
                    || receipt.operation_id != item.approval.operation_id
                    || receipt.attachment_id != row.id
                    || receipt.approval_revision != row.revision
                    || receipt.selected_mode != sdk_mode(row.mode)
                    || !lower_hex(&receipt.nonce, 32)
                    || !lower_hex(&receipt.provider_instance, 32))
            {
                return Err("Managed cycle receipt does not match its saved attachment".into());
            }
        }
        Ok(())
    }
}

/// An exclusive registry handle. Hold it while checking known native/managed
/// roots and reserving an attachment. It does not lock independent app stores.
pub struct Registry {
    dir: Dir,
    _lock: std::fs::File,
    proof: RootProof,
    private_root: RootProof,
}

impl Registry {
    /// A complete read-only snapshot for a report observation, not a registry
    /// transaction. Never takes the writer lock or creates missing state. The
    /// writer's atomic rename leaves this held file as one complete version;
    /// callers must still revalidate current Provider/approval after the read.
    pub fn observe_existing(centeral_private_dir: &Path) -> Result<RegistryData, String> {
        let private_root =
            RootProof::open_existing(centeral_private_dir).map_err(|e| e.to_string())?;
        let directory = centeral_private_dir.join("managed-sync");
        let proof = RootProof::open_existing(&directory).map_err(|e| e.to_string())?;
        let dir = directory_no_follow(&directory, false)?;
        let metadata = dir.dir_metadata().map_err(io)?;
        if metadata.dev() != proof.snapshot().identity().device()
            || metadata.ino() != proof.snapshot().identity().inode()
        {
            return Err("Managed registry directory changed while observing".into());
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut file = dir.open_with(FILE, &options).map_err(io)?;
        if !file.metadata().map_err(io)?.is_file() {
            return Err("Managed registry is not a file".into());
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() > LIMIT {
            return Err("Managed registry exceeds its bounded read size".into());
        }
        let data: RegistryData = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Managed registry is unreadable: {e}"))?;
        data.validate()?;
        proof.verify_current().map_err(|e| e.to_string())?;
        private_root.verify_current().map_err(|e| e.to_string())?;
        Ok(data)
    }

    pub fn open(centeral_private_dir: &Path) -> Result<Self, String> {
        let directory = centeral_private_dir.join("managed-sync");
        let dir = directory_no_follow(&directory, true)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = dir
            .open_with("registry.lock", &options)
            .map_err(io)?
            .into_std();
        if !lock.metadata().map_err(io)?.is_file() {
            return Err("Managed registry lock is not a file".into());
        }
        lock.try_lock()
            .map_err(|e| format!("Managed folder registry is in use: {e}"))?;
        let proof = RootProof::open_existing(&directory).map_err(|e| e.to_string())?;
        let metadata = dir.dir_metadata().map_err(io)?;
        if metadata.dev() != proof.snapshot().identity().device()
            || metadata.ino() != proof.snapshot().identity().inode()
        {
            return Err("Managed registry directory changed while opening".into());
        }
        let private_root =
            RootProof::open_existing(centeral_private_dir).map_err(|e| e.to_string())?;
        Ok(Self {
            dir,
            _lock: lock,
            proof,
            private_root,
        })
    }

    pub fn load(&self) -> Result<RegistryData, String> {
        self.proof.verify_current().map_err(|e| e.to_string())?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut file = match self.dir.open_with(FILE, &options) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A missing registry beside existing stores is data loss, not an
                // empty installation. Preserve it for explicit recovery.
                for entry in self.dir.entries().map_err(io)? {
                    let name = entry.map_err(io)?.file_name();
                    if name != "registry.lock" {
                        return Err(
                            "Managed folder registry is missing beside retained state".into()
                        );
                    }
                }
                return Ok(RegistryData::default());
            }
            Err(error) => return Err(io(error)),
        };
        if !file.metadata().map_err(io)?.is_file() {
            return Err("Managed folder registry is not a file".into());
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() > LIMIT {
            return Err("Managed folder registry exceeds its bounded read size".into());
        }
        let data: RegistryData = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Managed folder registry is unreadable: {e}"))?;
        data.validate()?;
        Ok(data)
    }

    pub fn save(&self, data: &RegistryData) -> Result<(), String> {
        self.proof.verify_current().map_err(|e| e.to_string())?;
        data.validate()?;
        let bytes = serde_json::to_vec(data).map_err(|e| e.to_string())?;
        if bytes.len() > LIMIT {
            return Err("Managed folder registry exceeds its bounded size".into());
        }
        let temporary = format!("attachments-{}.tmp", StoreId::generate().as_str());
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = self.dir.open_with(&temporary, &options).map_err(io)?;
        file.write_all(&bytes).map_err(io)?;
        file.sync_all().map_err(io)?;
        drop(file);
        self.dir.rename(&temporary, &self.dir, FILE).map_err(io)?;
        sync_directory(&self.dir).map_err(|error| {
            format!("Registry rename completed but durability is uncertain: {error}")
        })?;
        self.proof
            .verify_current()
            .map_err(|e| format!("Registry was written but its path changed: {e}"))?;
        Ok(())
    }

    /// All conflicts are checked with held no-follow capabilities. Unknown or
    /// unreadable known roots are errors, not permission to schedule a writer.
    pub fn check_roots(
        &self,
        selected: &RootProof,
        data: &RegistryData,
        native_roots: &[PathBuf],
        excluding: Option<&StoreId>,
    ) -> Result<(), String> {
        data.validate()?;
        selected.verify_current().map_err(|e| e.to_string())?;
        if selected
            .overlaps(&self.private_root)
            .map_err(|e| e.to_string())?
        {
            return Err("Choose a folder outside Centeral's private managed data".into());
        }
        for root in native_roots {
            let other = RootProof::open_existing(root).map_err(|e| e.to_string())?;
            if selected.overlaps(&other).map_err(|e| e.to_string())? {
                return Err("This folder overlaps a saved native folder attachment".into());
            }
        }
        for item in &data.records {
            if item.view.stopped || excluding == Some(&item.store_id) {
                continue;
            }
            let other =
                RootProof::open_existing(&item.view.local_root).map_err(|e| e.to_string())?;
            other
                .verify_snapshot(&item.root)
                .map_err(|e| e.to_string())?;
            if selected.overlaps(&other).map_err(|e| e.to_string())? {
                return Err("This folder overlaps another managed application folder".into());
            }
        }
        for pending in &data.approvals {
            if excluding == Some(&pending.store_id) {
                continue;
            }
            let other = RootProof::open_existing(pending.review.root.selected_path())
                .map_err(|e| e.to_string())?;
            other
                .verify_snapshot(&pending.review.root)
                .map_err(|e| e.to_string())?;
            if selected.overlaps(&other).map_err(|e| e.to_string())? {
                return Err("This folder overlaps an unfinished managed approval".into());
            }
        }
        Ok(())
    }
}

fn sdk_mode(mode: centeralsync_core::SyncMode) -> ManagedSyncMode {
    match mode {
        centeralsync_core::SyncMode::SendReceive => ManagedSyncMode::SendReceive,
        centeralsync_core::SyncMode::SendOnly => ManagedSyncMode::SendOnly,
        centeralsync_core::SyncMode::ReceiveOnly => ManagedSyncMode::ReceiveOnly,
    }
}

fn lower_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn io(error: std::io::Error) -> String {
    error.to_string()
}

fn directory_no_follow(path: &Path, create: bool) -> Result<Dir, String> {
    if !path.is_absolute() {
        return Err("Centeral private storage must be absolute".into());
    }
    let mut anchor = PathBuf::new();
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
            Component::RootDir => anchor.push(component.as_os_str()),
            Component::Normal(name) => names.push(name),
            Component::CurDir => {}
            Component::ParentDir => return Err("Parent traversal in managed storage".into()),
        }
    }
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority()).map_err(io)?;
    for name in names {
        dir = match dir.open_dir_nofollow(name) {
            Ok(child) => child,
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                match dir.create_dir(name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(io(error)),
                }
                sync_directory(&dir)?;
                dir.open_dir_nofollow(name).map_err(io)?
            }
            Err(error) => return Err(io(error)),
        };
    }
    Ok(dir)
}

#[cfg(unix)]
fn sync_directory(dir: &Dir) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(".", &options)
        .map_err(io)?
        .sync_all()
        .map_err(io)
}
#[cfg(not(unix))]
fn sync_directory(_dir: &Dir) -> Result<(), String> {
    // Matches core storage's platform policy: file data is synced everywhere;
    // directory fsync is performed on Unix where core supports that operation.
    Ok(())
}

#[cfg(test)]
#[path = "managed_registry_tests.rs"]
mod tests;

#[cfg(test)]
pub(super) fn fixture_record(root: &Path) -> StoredAttachment {
    tests::record(root)
}
