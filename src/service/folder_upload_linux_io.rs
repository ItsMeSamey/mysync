//! Capability-relative new-file storage. No overwrite/delete of destinations.
//! Journals belong to this original upload, not Sync or Send. Unknown mutation
//! outcomes retain their files; process restart never automatically resumes IO.
#[path = "folder_upload_recovery.rs"]
pub(super) mod recovery;

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt};
use centeral_sdk::{file_transfer::TransferDigest, live_folder_upload as wire};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    sync::atomic::{AtomicU8, Ordering},
};

pub(super) const PREFIX: &str = ".centeral-folder-upload-";
const OPEN: u8 = 0;
const COMMITTING: u8 = 1;
const STOPPED: u8 = 2;
const MAX_JOURNAL: usize = 16 * 1024;
fn error() -> String {
    "Original upload requires retained recovery".into()
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    #[serde(default, skip_serializing_if = "wire::UploadProfile::is_legacy")]
    pub profile: wire::UploadProfile,
    pub provider: String,
    pub account: String,
    pub device: String,
    pub app: String,
    pub resource: String,
    pub public_key: String,
    pub export: String,
    pub revision: u64,
    pub root_identity: String,
    pub session: String,
    pub peer_account: String,
    pub peer_device: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerRecord {
    version: u16,
    device: u64,
    inode: u64,
    nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<recovery::AnchorIdentity>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u16,
    binding: Binding,
    receipt: wire::Receipt,
    parent_device: u64,
    parent_inode: u64,
    partial_device: u64,
    partial_inode: u64,
    commit_intent: bool,
}
struct Upload {
    parent: Dir,
    stage: Option<Dir>,
    stage_name: String,
    partial: Option<cap_std::fs::File>,
    journal: Journal,
    digest: TransferDigest,
    uncertain: bool,
    acknowledging: bool,
    gate: std::sync::Arc<AtomicU8>,
}
/// One operation can cross the irreversible admission point once. Stop cannot
/// relabel an admitted commit as cancellation, even before its syscall begins.
#[derive(Clone)]
pub(super) struct CommitPermit {
    gate: std::sync::Arc<AtomicU8>,
}
impl CommitPermit {
    pub(super) fn admit(&self) -> Result<(), String> {
        self.gate
            .compare_exchange(OPEN, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| error())
    }
}
pub(super) struct Store {
    approval: wire::UploadApproval,
    root: Dir,
    stage: Option<Dir>,
    name: String,
    identity: (u64, u64),
    ready: bool,
    stage_retiring: bool,
    stage_retired: bool,
    uploads: BTreeMap<(String, u64), Upload>,
    highest: BTreeMap<String, u64>,
    retired: BTreeMap<String, (Binding, u64)>,
    stopped: bool,
    recovery: Option<recovery::RecoverableStore>,
}
#[derive(Clone, Debug)]
pub struct RecoveryReport {
    pub staging_name: String,
    pub saved_operations: usize,
    pub unresolved_operations: usize,
    pub automatic_resume_supported: bool,
    /// Saved journal facts only, not reconstructed remote authority or proof of
    /// current destination bytes after another process may have changed them.
    pub records: Vec<RecoveryRecord>,
}
#[derive(Clone, Debug)]
pub struct RecoveryRecord {
    pub profile: wire::UploadProfile,
    pub session: String,
    pub peer_account: String,
    pub receipt: wire::Receipt,
}
impl Store {
    /// Construct and retain this owner before the first filesystem mutation.
    pub(super) fn prepare(root: Dir) -> Result<Self, String> {
        Self::prepare_for(root, wire::UploadProfile::LegacyV1)
    }
    pub(super) fn profile(&self) -> wire::UploadProfile {
        self.approval.base()
    }
    pub(super) fn approval(&self) -> wire::UploadApproval {
        self.approval
    }
    pub(super) fn prepare_for(root: Dir, profile: wire::UploadProfile) -> Result<Self, String> {
        Self::prepare_approval(
            root,
            wire::UploadApproval::single(profile).map_err(|_| error())?,
        )
    }
    pub(super) fn prepare_approval(
        root: Dir,
        approval: wire::UploadApproval,
    ) -> Result<Self, String> {
        approval.validate().map_err(|_| error())?;
        let meta = root.dir_metadata().map_err(|_| error())?;
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let name = format!("{PREFIX}{nonce}");
        Ok(Self {
            approval,
            root,
            stage: None,
            name,
            identity: (meta.dev(), meta.ino()),
            ready: false,
            stage_retiring: false,
            stage_retired: false,
            uploads: BTreeMap::new(),
            highest: BTreeMap::new(),
            retired: BTreeMap::new(),
            stopped: false,
            recovery: None,
        })
    }
    /// Opt-in new-format ownership; no stage is created by preparation. The
    /// caller must durably save recovery_anchor after initialize and before Start.
    pub(super) fn prepare_recoverable(
        root: Dir,
        approval: wire::UploadApproval,
        scope: centeral_sdk::live_folder_policy::FolderPolicyScope,
        expected_durable_root: Option<&str>,
        ledger: &recovery::LedgerOwner,
    ) -> Result<Self, String> {
        approval.validate().map_err(|_| error())?;
        if recovery::recovery_availability(&root, &scope, expected_durable_root, ledger)?
            == recovery::RecoveryAvailability::UnsupportedIdentity
        {
            // Only explicit unsupported birth identity before any stage mutation:
            // retain normal v1 Add behavior, with no cold-retirement anchor.
            return Self::prepare_approval(root, approval);
        }
        let recovery = recovery::RecoverableStore::prepare(
            &root,
            scope,
            expected_durable_root.ok_or_else(error)?,
            ledger,
        )?;
        let mut store = Self::prepare_approval(root, approval)?;
        store.recovery = Some(recovery);
        Ok(store)
    }
    pub(super) fn recovery_anchor(&self) -> Option<recovery::RecoveryAnchor> {
        self.recovery.as_ref().and_then(|r| r.anchor.clone())
    }
    /// Failed initialization retains the original root, staging name and any
    /// acquired descriptors. It never produces an upload capability.
    pub(super) fn initialize(&mut self) -> Result<(), String> {
        if self.stage.is_some() || self.ready || self.stopped {
            return Err(error());
        }
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        self.root
            .create_dir_with(&self.name, &builder)
            .map_err(|_| error())?;
        self.stage = Some(
            self.root
                .open_dir_nofollow(&self.name)
                .map_err(|_| error())?,
        );
        let stage = self.stage.as_ref().ok_or_else(error)?;
        let nonce = self.name.strip_prefix(PREFIX).ok_or_else(error)?.to_owned();
        let owner = if let Some(recovery) = self.recovery.as_mut() {
            recovery.initialize(&self.root, stage, &self.name, self.approval)?
        } else {
            OwnerRecord {
                version: 1,
                device: self.identity.0,
                inode: self.identity.1,
                nonce,
                anchor: None,
            }
        };
        persist_json(stage, "owner.json", &owner)?;
        sync(&self.root)?;
        // Actual exclusive publication support, wholly inside our private stage.
        let probe = create(stage, "probe")?;
        probe.sync_all().map_err(|_| error())?;
        stage
            .hard_link("probe", stage, "probe-link")
            .map_err(|_| error())?;
        stage.remove_file("probe-link").map_err(|_| error())?;
        stage.remove_file("probe").map_err(|_| error())?;
        sync(stage)?;
        self.ready = true;
        Ok(())
    }
    pub(super) fn staging_name(&self) -> &str {
        &self.name
    }
    fn root_current(&self) -> Result<(), String> {
        let meta = self.root.dir_metadata().map_err(|_| error())?;
        if (meta.dev(), meta.ino()) != self.identity {
            return Err(error());
        }
        Ok(())
    }
    pub(super) fn begin(
        &mut self,
        binding: Binding,
        operation: u64,
        intent: wire::Intent,
        parent: Dir,
    ) -> Result<wire::Receipt, String> {
        self.root_current()?;
        intent.validate_for(&binding.profile).map_err(|_| error())?;
        if self
            .approval
            .for_requested(&binding.profile)
            .map_err(|_| error())?
            != binding.profile
        {
            return Err("Upload session limits changed".into());
        }
        if !self.ready
            || self.stopped
            || operation == 0
            || operation <= self.highest.get(&binding.session).copied().unwrap_or(0)
            || self.uploads.len() >= self.approval.base().limits().max_operations as usize
            || self
                .uploads
                .values()
                .map(|row| row.journal.receipt.intent.size)
                .sum::<u64>()
                .checked_add(intent.size)
                .is_none_or(|bytes| bytes > self.approval.base().limits().max_receiving_bytes)
        {
            return Err("Upload receiving capacity or identity unavailable".into());
        }
        let metadata = parent.dir_metadata().map_err(|_| error())?;
        if metadata.dev() != self.identity.0 {
            return Err("Upload destination is on another filesystem".into());
        }
        let stage_name = hex::encode(rand::random::<[u8; 16]>());
        let digest = TransferDigest::default();
        let receipt = wire::Receipt {
            operation,
            intent,
            bytes: 0,
            sha256: digest.sha256(),
            phase: wire::Phase::RecoveryRequired,
        };
        let journal = Journal {
            version: if binding.profile.is_legacy() { 1 } else { 2 },
            binding: binding.clone(),
            receipt,
            parent_device: metadata.dev(),
            parent_inode: metadata.ino(),
            partial_device: 0,
            partial_inode: 0,
            commit_intent: false,
        };
        let upload = Upload {
            parent,
            stage: None,
            stage_name,
            partial: None,
            journal,
            digest,
            uncertain: true,
            acknowledging: false,
            gate: std::sync::Arc::new(AtomicU8::new(OPEN)),
        };
        // The operation identity is consumed before mkdir/create/journal IO.
        // Every failure remains recoverable by Get as an unresolved receipt.
        self.highest.insert(binding.session.clone(), operation);
        let key = (binding.session, operation);
        self.uploads.insert(key.clone(), upload);
        let upload = self.uploads.get_mut(&key).ok_or_else(error)?;
        let stage = self.stage.as_ref().ok_or_else(error)?;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        stage
            .create_dir_with(&upload.stage_name, &builder)
            .map_err(|_| error())?;
        sync(stage)?;
        upload.stage = Some(
            stage
                .open_dir_nofollow(&upload.stage_name)
                .map_err(|_| error())?,
        );
        upload.partial = Some(create(upload.stage()?, "payload.partial")?);
        let partial = upload.partial.as_ref().ok_or_else(error)?;
        partial.sync_all().map_err(|_| error())?;
        let meta = partial.metadata().map_err(|_| error())?;
        upload.journal.partial_device = meta.dev();
        upload.journal.partial_inode = meta.ino();
        upload.journal.receipt.phase = wire::Phase::Receiving;
        if let Err(failure) = persist_json(upload.stage()?, "journal.json", &upload.journal) {
            upload.journal.receipt.phase = wire::Phase::RecoveryRequired;
            return Err(failure);
        }
        upload.uncertain = false;
        Ok(upload.journal.receipt.clone())
    }
    fn get_mut(&mut self, binding: &Binding, operation: u64) -> Result<&mut Upload, String> {
        let upload = self
            .uploads
            .get_mut(&(binding.session.clone(), operation))
            .ok_or("Original upload unavailable")?;
        if upload.journal.binding != *binding {
            return Err("Original upload binding changed".into());
        }
        Ok(upload)
    }
    pub(super) fn not_admitted(&self, binding: &Binding, operation: u64) -> bool {
        operation > 0
            && !self
                .uploads
                .contains_key(&(binding.session.clone(), operation))
            && self
                .retired
                .get(&binding.session)
                .is_none_or(|(_, through)| operation > *through)
    }
    pub(super) fn get(
        &mut self,
        binding: &Binding,
        operation: u64,
    ) -> Result<wire::Receipt, String> {
        Ok(self.get_mut(binding, operation)?.journal.receipt.clone())
    }
    pub(super) fn chunk(
        &mut self,
        binding: &Binding,
        operation: u64,
        offset: u64,
        bytes: &[u8],
        parent: &Dir,
    ) -> Result<wire::Receipt, String> {
        if self.stopped {
            return Err("Upload stopped".into());
        }
        let upload = self.get_mut(binding, operation)?;
        upload.check(parent)?;
        if upload.uncertain
            || upload.gate.load(Ordering::Acquire) != OPEN
            || upload.journal.receipt.phase != wire::Phase::Receiving
            || offset != upload.digest.bytes()
            || bytes.is_empty()
            || bytes.len() > binding.profile.limits().max_chunk_bytes as usize
            || offset
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > upload.journal.receipt.intent.size)
        {
            return Err(error());
        }
        upload.uncertain = true;
        let result = (|| {
            upload
                .partial
                .as_mut()
                .ok_or_else(error)?
                .write_all(bytes)
                .map_err(|_| error())?;
            upload
                .partial
                .as_ref()
                .ok_or_else(error)?
                .sync_all()
                .map_err(|_| error())?;
            upload.digest.update(bytes).map_err(|_| error())?;
            upload.journal.receipt.bytes = upload.digest.bytes();
            upload.journal.receipt.sha256 = upload.digest.sha256();
            persist_json(upload.stage()?, "journal.json", &upload.journal)
        })();
        upload.uncertain = result.is_err();
        if upload.uncertain {
            upload.journal.receipt.phase = wire::Phase::RecoveryRequired;
        }
        result?;
        Ok(upload.journal.receipt.clone())
    }
    pub(super) fn permit(
        &mut self,
        binding: &Binding,
        operation: u64,
    ) -> Result<CommitPermit, String> {
        if self.stopped {
            return Err("Upload stopped".into());
        }
        let upload = self.get_mut(binding, operation)?;
        if upload.uncertain
            || upload.journal.receipt.phase != wire::Phase::Receiving
            || upload.digest.bytes() != upload.journal.receipt.intent.size
            || upload.digest.sha256() != upload.journal.receipt.intent.sha256
        {
            return Err("Upload content is not verified".into());
        }
        Ok(CommitPermit {
            gate: upload.gate.clone(),
        })
    }
    pub(super) fn commit(
        &mut self,
        binding: &Binding,
        operation: u64,
        parent: &Dir,
    ) -> Result<wire::Receipt, String> {
        let upload = self.get_mut(binding, operation)?;
        if upload.gate.load(Ordering::Acquire) != COMMITTING
            || upload.journal.commit_intent
            || upload.uncertain
        {
            return Err(error());
        }
        if let Err(failure) = upload.check(parent) {
            upload.journal.receipt.phase = wire::Phase::Cancelled;
            upload.gate.store(STOPPED, Ordering::Release);
            upload.uncertain = true;
            persist_json(upload.stage()?, "journal.json", &upload.journal)?;
            upload.uncertain = false;
            return Err(failure);
        }
        upload.uncertain = true;
        upload.journal.commit_intent = true;
        let result = (|| {
            persist_json(upload.stage()?, "journal.json", &upload.journal)?;
            match upload.stage()?.hard_link(
                "payload.partial",
                &upload.parent,
                &upload.journal.receipt.intent.name,
            ) {
                Ok(()) => {}
                Err(error_value) if error_value.kind() == std::io::ErrorKind::AlreadyExists => {
                    upload.journal.receipt.phase = wire::Phase::Conflict;
                    persist_json(upload.stage()?, "journal.json", &upload.journal)?;
                    return Ok(());
                }
                Err(_) => return Err(error()),
            }
            sync(&upload.parent)?;
            upload.journal.receipt.phase = wire::Phase::Committed;
            persist_json(upload.stage()?, "journal.json", &upload.journal)
        })();
        upload.uncertain = result.is_err();
        if upload.uncertain {
            upload.journal.receipt.phase = wire::Phase::RecoveryRequired;
        }
        result?;
        Ok(upload.journal.receipt.clone())
    }
    pub(super) fn cancel(
        &mut self,
        binding: &Binding,
        operation: u64,
    ) -> Result<wire::Receipt, String> {
        let upload = self.get_mut(binding, operation)?;
        if upload.journal.receipt.terminal() {
            if upload.uncertain && upload.journal.receipt.phase == wire::Phase::Cancelled {
                persist_json(upload.stage()?, "journal.json", &upload.journal)?;
                upload.uncertain = false;
            }
            return Ok(upload.journal.receipt.clone());
        }
        if upload.uncertain
            || upload
                .gate
                .compare_exchange(OPEN, STOPPED, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Ok(upload.journal.receipt.clone());
        }
        upload.journal.receipt.phase = wire::Phase::Cancelled;
        upload.uncertain = true;
        persist_json(upload.stage()?, "journal.json", &upload.journal)?;
        upload.uncertain = false;
        Ok(upload.journal.receipt.clone())
    }
    pub(super) fn forget(
        &mut self,
        binding: &Binding,
        receipt: &wire::Receipt,
    ) -> Result<(), String> {
        // Acknowledged prefixes retain their outcome even after journal removal.
        // They cannot be used to re-admit a consumed operation identity.
        if let Some((original, through)) = self.retired.get(&binding.session) {
            if original != binding {
                return Err(error());
            }
            if receipt.operation <= *through {
                if self.stopped && self.uploads.is_empty() {
                    self.retire_stage()?;
                }
                return Ok(());
            }
        }
        if self
            .uploads
            .keys()
            .any(|(session, id)| session == &binding.session && *id < receipt.operation)
        {
            return Err("Acknowledge earlier original uploads first".into());
        }
        let stage = self.stage.as_ref().ok_or_else(error)?;
        let key = (binding.session.clone(), receipt.operation);
        let upload = self.uploads.get_mut(&key).ok_or_else(error)?;
        if upload.journal.binding != *binding
            || upload.uncertain
            || &upload.journal.receipt != receipt
            || !receipt.terminal()
        {
            return Err("Original upload is not settled and acknowledged".into());
        }
        if !upload.acknowledging {
            upload.partial_identity_current()?;
            // The destination may have been edited/deleted after its committed
            // receipt. Acknowledgement removes only our private staging link.
            persist_json(upload.stage()?, "acknowledged.json", &upload.journal)?;
            upload.acknowledging = true;
        }
        let held = upload.stage()?.dir_metadata().map_err(|_| error())?;
        match stage.symlink_metadata(&upload.stage_name) {
            Ok(named)
                if named.is_dir() && (named.dev(), named.ino()) == (held.dev(), held.ino()) =>
            {
                remove_owned_file(upload.stage()?, "payload.partial")?;
                remove_owned_file(upload.stage()?, "journal.json")?;
                remove_owned_file(upload.stage()?, "acknowledged.json")?;
                sync(upload.stage()?)?;
                stage.remove_dir(&upload.stage_name).map_err(|_| error())?;
            }
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(error()),
        }
        sync(stage)?;
        self.uploads.remove(&key);
        self.retired.insert(
            binding.session.clone(),
            (binding.clone(), receipt.operation),
        );
        if self.stopped && self.uploads.is_empty() {
            self.retire_stage()?;
        }
        Ok(())
    }
    /// Parent/root validation failed before the admitted hard-link attempt.
    /// This records known cancellation, never a claim that a syscall rolled back.
    pub(super) fn reject_admitted(
        &mut self,
        binding: &Binding,
        operation: u64,
    ) -> Result<(), String> {
        let upload = self.get_mut(binding, operation)?;
        if upload.gate.load(Ordering::Acquire) != COMMITTING
            || upload.journal.commit_intent
            || upload.uncertain
        {
            return Err(error());
        }
        upload.gate.store(STOPPED, Ordering::Release);
        upload.journal.receipt.phase = wire::Phase::Cancelled;
        upload.uncertain = true;
        persist_json(upload.stage()?, "journal.json", &upload.journal)?;
        upload.uncertain = false;
        Ok(())
    }
    pub(super) fn acknowledge_local(
        &mut self,
        session: &str,
        peer_account: &str,
        receipt: &wire::Receipt,
        profile: wire::UploadProfile,
    ) -> Result<(), String> {
        if !self.stopped {
            return Err("Original upload admission is still open".into());
        }
        let binding = self
            .uploads
            .get(&(session.into(), receipt.operation))
            .map(|row| row.journal.binding.clone())
            .or_else(|| {
                self.retired
                    .get(session)
                    .map(|(binding, _)| binding.clone())
            })
            .ok_or("Original upload unavailable")?;
        if binding.peer_account != peer_account || binding.profile != profile {
            return Err(error());
        }
        self.forget(&binding, receipt)
    }
    pub(super) fn unacknowledged(&self) -> bool {
        !self.ready || !self.uploads.is_empty()
    }
    pub(super) fn staging_retired(&self) -> bool {
        self.stage_retired
    }
    pub(super) fn receipts(&self) -> Vec<(Binding, wire::Receipt)> {
        self.uploads
            .values()
            .map(|row| (row.journal.binding.clone(), row.journal.receipt.clone()))
            .collect()
    }
    /// No destination mutation. Already admitted commits are resolved by their
    /// original worker before this cleanup is called; unknown files stay owned.
    pub(super) fn stop(&mut self) -> Result<(), String> {
        self.stopped = true;
        let originals = self
            .uploads
            .values()
            .map(|row| (row.journal.binding.clone(), row.journal.receipt.operation))
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for (binding, id) in originals {
            if let Err(error) = self.cancel(&binding, id) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            if self.ready && self.uploads.is_empty() {
                self.retire_stage()?;
            }
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    fn retire_stage(&mut self) -> Result<(), String> {
        if self.stage_retired {
            return Ok(());
        }
        if !self.stopped || !self.ready || !self.uploads.is_empty() {
            return Err(error());
        }
        let stage = self.stage.as_ref().ok_or_else(error)?;
        let held = stage.dir_metadata().map_err(|_| error())?;
        match self.root.symlink_metadata(&self.name) {
            Ok(named)
                if named.is_dir() && (named.dev(), named.ino()) == (held.dev(), held.ino()) =>
            {
                if !self.stage_retiring && !private_stage(&self.root, &self.name)? {
                    return Err(error());
                }
                if !self.stage_retiring
                    && let Some(recovery) = self.recovery.as_ref()
                {
                    recovery.validate_current(&self.root, stage, &self.name)?;
                }
                self.stage_retiring = true;
                remove_owned_file(stage, "owner.json")?;
                if let Some(recovery) = self.recovery.as_mut() {
                    recovery.remove_lock(stage)?;
                }
                sync(stage)?;
                self.root.remove_dir(&self.name).map_err(|_| error())?;
            }
            Err(value) if value.kind() == std::io::ErrorKind::NotFound && self.stage_retiring => {}
            _ => return Err(error()),
        }
        sync(&self.root)?;
        self.stage_retired = true;
        Ok(())
    }
}
impl Upload {
    fn stage(&self) -> Result<&Dir, String> {
        self.stage.as_ref().ok_or_else(error)
    }
    fn partial_identity_current(&self) -> Result<(), String> {
        let named = self
            .stage()?
            .symlink_metadata("payload.partial")
            .map_err(|_| error())?;
        let held = self
            .partial
            .as_ref()
            .ok_or_else(error)?
            .metadata()
            .map_err(|_| error())?;
        if !named.is_file()
            || (named.dev(), named.ino())
                != (self.journal.partial_device, self.journal.partial_inode)
            || (held.dev(), held.ino()) != (self.journal.partial_device, self.journal.partial_inode)
        {
            return Err(error());
        }
        Ok(())
    }
    fn partial_current(&self) -> Result<(), String> {
        self.partial_identity_current()?;
        if self
            .partial
            .as_ref()
            .ok_or_else(error)?
            .metadata()
            .map_err(|_| error())?
            .len()
            != self.digest.bytes()
        {
            return Err(error());
        }
        Ok(())
    }
    fn check(&self, parent: &Dir) -> Result<(), String> {
        let current = parent.dir_metadata().map_err(|_| error())?;
        if (current.dev(), current.ino()) != (self.journal.parent_device, self.journal.parent_inode)
        {
            return Err(error());
        }
        self.partial_current()
    }
}
fn remove_owned_file(dir: &Dir, name: &str) -> Result<(), String> {
    match dir.remove_file(name) {
        Ok(()) => Ok(()),
        Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(error()),
    }
}
fn create(dir: &Dir, name: &str) -> Result<cap_std::fs::File, String> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .follow(FollowSymlinks::No);
    dir.open_with(name, &options).map_err(|_| error())
}
fn sync(dir: &Dir) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(".", &options)
        .map_err(|_| error())?
        .sync_all()
        .map_err(|_| error())
}
fn persist_json<T: Serialize>(dir: &Dir, name: &str, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| error())?;
    if bytes.len() > MAX_JOURNAL {
        return Err(error());
    }
    let next = format!("next-{}", hex::encode(rand::random::<[u8; 16]>()));
    let mut file = create(dir, &next)?;
    file.write_all(&bytes).map_err(|_| error())?;
    file.sync_all().map_err(|_| error())?;
    drop(file);
    dir.rename(&next, dir, name).map_err(|_| error())?;
    sync(dir)
}
fn read_json<T: for<'de> Deserialize<'de>>(dir: &Dir, name: &str) -> Result<T, String> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let file = dir.open_with(name, &options).map_err(|_| error())?;
    if !file.metadata().map_err(|_| error())?.is_file() {
        return Err(error());
    }
    let mut bytes = Vec::new();
    file.take((MAX_JOURNAL + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| error())?;
    if bytes.len() > MAX_JOURNAL {
        return Err(error());
    }
    serde_json::from_slice(&bytes).map_err(|_| error())
}
/// Called by directory listing: internal upload payloads are never served as
/// ordinary shared files, including after restart. Unknown lookalikes fail the
/// listing rather than silently hiding unrelated user files.
pub(super) fn private_stage(parent: &Dir, name: &str) -> Result<bool, String> {
    if !name.starts_with(PREFIX) {
        return Ok(false);
    }
    let stage = parent.open_dir_nofollow(name).map_err(|_| error())?;
    let owner: OwnerRecord = read_json(&stage, "owner.json")?;
    let meta = parent.dir_metadata().map_err(|_| error())?;
    if owner.version == 2 {
        recovery::validate_record(parent, &stage, name, &owner)?;
        return Ok(true);
    }
    if owner.version != 1
        || owner.anchor.is_some()
        || format!("{PREFIX}{}", owner.nonce) != name
        || (owner.device, owner.inode) != (meta.dev(), meta.ino())
    {
        return Err(error());
    }
    Ok(true)
}
fn operation_nonce(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.len() == 32
            && name
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Counts include interrupted operation slots. Only validated durable journals
/// produce records. Inspection never resumes or retires an operation.
pub(super) fn inspect_recovery(root: &Dir, name: &str) -> Result<RecoveryReport, String> {
    if !private_stage(root, name)? {
        return Err(error());
    }
    let stage = root.open_dir_nofollow(name).map_err(|_| error())?;
    let owner: OwnerRecord = read_json(&stage, "owner.json")?;
    let mut saved = 0;
    let mut unresolved = 0;
    let mut records = Vec::new();
    for entry in stage.entries().map_err(|_| error())? {
        let entry = entry.map_err(|_| error())?;
        if entry.file_name() == "owner.json"
            || (owner.version == 2 && entry.file_name() == "stage.lock")
        {
            // private_stage validated the exact v2 lock identity. Unknown files
            // retain the old strict failure behavior and are never hidden here.
            continue;
        }
        let directory = stage
            .open_dir_nofollow(entry.file_name())
            .map_err(|_| error())?;
        saved += 1;
        if saved > wire::MAX_OPERATIONS {
            return Err("Recovery report exceeds operation bound".into());
        }
        match directory.symlink_metadata("journal.json") {
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => {
                // Creation and acknowledged cleanup both have a window with no
                // journal. Count an opaque operation slot without inferring a
                // receipt or giving it any authority over files on disk.
                if !operation_nonce(&entry.file_name()) {
                    return Err(error());
                }
                for remainder in directory.entries().map_err(|_| error())? {
                    let remainder = remainder.map_err(|_| error())?;
                    let name = remainder.file_name();
                    let known = name == "acknowledged.json"
                        || name == "payload.partial"
                        || name
                            .to_str()
                            .and_then(|s| s.strip_prefix("next-"))
                            .is_some_and(|nonce| operation_nonce(nonce.as_ref()));
                    if !known || !remainder.file_type().map_err(|_| error())?.is_file() {
                        return Err(error());
                    }
                }
                unresolved += 1;
                continue;
            }
            Ok(_) => {}
            Err(_) => return Err(error()),
        }
        let journal: Journal = read_json(&directory, "journal.json")?;
        journal
            .receipt
            .validate_for(&journal.binding.profile)
            .map_err(|_| error())?;
        if journal.version
            != (if journal.binding.profile.is_legacy() {
                1
            } else {
                2
            })
        {
            return Err(error());
        }
        if !journal.receipt.terminal() {
            unresolved += 1;
        }
        records.push(RecoveryRecord {
            profile: journal.binding.profile,
            session: journal.binding.session,
            peer_account: journal.binding.peer_account,
            receipt: journal.receipt,
        });
    }
    Ok(RecoveryReport {
        staging_name: name.into(),
        saved_operations: saved,
        unresolved_operations: unresolved,
        automatic_resume_supported: false,
        records,
    })
}

#[cfg(test)]
pub(super) fn verify_retained_upload_storage() {
    use super::folder_read_linux_io::Root;
    use std::sync::atomic::AtomicBool;
    let temp = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);
    let root = Root::open(temp.path(), &stop).unwrap();
    let mut store = Store::prepare(root.upload_root(&stop).unwrap()).unwrap();
    store.initialize().unwrap();
    let binding = Binding {
        profile: wire::UploadProfile::LegacyV1,
        provider: "original-provider".into(),
        account: "a".repeat(64),
        device: "b".repeat(64),
        app: "owned.upload".into(),
        resource: "folder".into(),
        public_key: "c".repeat(64),
        export: "original-export".into(),
        revision: 1,
        root_identity: "original-root".into(),
        session: "session-a".into(),
        peer_account: "d".repeat(64),
        peer_device: "e".repeat(64),
    };
    let bytes = b"owned staged bytes";
    let mut digest = TransferDigest::default();
    digest.update(bytes).unwrap();
    let intent = wire::Intent {
        parent: "root".into(),
        name: "New file.bin".into(),
        size: bytes.len() as u64,
        sha256: digest.sha256(),
    };
    store
        .begin(
            binding.clone(),
            1,
            intent.clone(),
            root.upload_root(&stop).unwrap(),
        )
        .unwrap();
    store
        .chunk(&binding, 1, 0, bytes, &root.upload_root(&stop).unwrap())
        .unwrap();
    store.permit(&binding, 1).unwrap().admit().unwrap();
    let committed = store
        .commit(&binding, 1, &root.upload_root(&stop).unwrap())
        .unwrap();
    assert_eq!(committed.phase, wire::Phase::Committed);
    let saved_stage = store.staging_name().to_owned();
    let committed_slot = store.uploads[&(binding.session.clone(), 1)]
        .stage_name
        .clone();
    let mut sibling_intent = intent.clone();
    sibling_intent.name = "Pending sibling.bin".into();
    store
        .begin(
            binding.clone(),
            2,
            sibling_intent.clone(),
            root.upload_root(&stop).unwrap(),
        )
        .unwrap();
    let sibling_receipt = store
        .chunk(
            &binding,
            2,
            0,
            &bytes[..4],
            &root.upload_root(&stop).unwrap(),
        )
        .unwrap();
    let sibling_slot = store.uploads[&(binding.session.clone(), 2)]
        .stage_name
        .clone();
    drop(store);
    drop(root);
    // Reopen the actual selected root and inspect disk records read-only. This
    // deliberately proves neither remote resume nor reconstructed root approval.
    let reopened = Root::open(temp.path(), &stop).unwrap();
    let report = inspect_recovery(&reopened.upload_root(&stop).unwrap(), &saved_stage).unwrap();
    assert_eq!(
        (report.saved_operations, report.unresolved_operations),
        (2, 1)
    );
    assert!(!report.automatic_resume_supported);
    // The second operation is already durable when acknowledgement of the
    // first one stops between unlinking its journal and removing its slot.
    let damaged = temp.path().join(&saved_stage).join(committed_slot);
    let sibling = temp.path().join(&saved_stage).join(sibling_slot);
    let sibling_journal = std::fs::read(sibling.join("journal.json")).unwrap();
    let acknowledged = std::fs::read(damaged.join("journal.json")).unwrap();
    std::fs::write(damaged.join("acknowledged.json"), &acknowledged).unwrap();
    std::fs::remove_file(damaged.join("payload.partial")).unwrap();
    std::fs::remove_file(damaged.join("journal.json")).unwrap();
    for acknowledged_present in [true, false] {
        if !acknowledged_present {
            std::fs::remove_file(damaged.join("acknowledged.json")).unwrap();
        }
        let partial =
            inspect_recovery(&reopened.upload_root(&stop).unwrap(), &saved_stage).unwrap();
        assert_eq!(
            (partial.saved_operations, partial.unresolved_operations),
            (2, 2)
        );
        assert_eq!(partial.records.len(), 1);
        assert_eq!(partial.records[0].receipt, sibling_receipt);
        assert_eq!(
            std::fs::read(sibling.join("journal.json")).unwrap(),
            sibling_journal
        );
        assert_eq!(
            std::fs::read(sibling.join("payload.partial")).unwrap(),
            &bytes[..4]
        );
        assert!(!temp.path().join(&sibling_intent.name).exists());
        assert!(!partial.automatic_resume_supported);
        assert_eq!(
            damaged.join("acknowledged.json").exists(),
            acknowledged_present
        );
        assert!(!damaged.join("journal.json").exists());
        if acknowledged_present {
            assert_eq!(
                std::fs::read(damaged.join("acknowledged.json")).unwrap(),
                acknowledged
            );
        }
        assert!(damaged.is_dir());
    }
    let temporary = damaged.join(format!("next-{}", "0".repeat(32)));
    std::fs::write(&temporary, b"partial journal").unwrap();
    let report = inspect_recovery(&reopened.upload_root(&stop).unwrap(), &saved_stage).unwrap();
    assert_eq!(
        (report.saved_operations, report.unresolved_operations),
        (2, 2)
    );
    assert_eq!(std::fs::read(&temporary).unwrap(), b"partial journal");
    std::os::unix::fs::symlink(&temporary, damaged.join("journal.json")).unwrap();
    assert!(inspect_recovery(&reopened.upload_root(&stop).unwrap(), &saved_stage).is_err());
    assert_eq!(
        std::fs::read(temp.path().join(&intent.name)).unwrap(),
        bytes
    );
    let mut fresh = Store::prepare(reopened.upload_root(&stop).unwrap()).unwrap();
    fresh.initialize().unwrap();
    let mut next = intent.clone();
    next.name = "Acknowledged file.bin".into();
    fresh
        .begin(
            binding.clone(),
            2,
            next.clone(),
            reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    fresh
        .chunk(&binding, 2, 0, bytes, &reopened.upload_root(&stop).unwrap())
        .unwrap();
    fresh.permit(&binding, 2).unwrap().admit().unwrap();
    let receipt = fresh
        .commit(&binding, 2, &reopened.upload_root(&stop).unwrap())
        .unwrap();
    let mut second_binding = binding.clone();
    second_binding.session = "session-b".into();
    let mut partial_intent = intent.clone();
    partial_intent.name = "Cancelled partial.bin".into();
    fresh
        .begin(
            second_binding.clone(),
            4,
            partial_intent.clone(),
            reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    fresh
        .chunk(
            &second_binding,
            4,
            0,
            &bytes[..4],
            &reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    let second_stage = fresh.uploads[&(second_binding.session.clone(), 4)]
        .stage_name
        .clone();
    let fresh_stage = temp.path().join(fresh.staging_name());
    std::fs::write(temp.path().join(&next.name), b"later local edit").unwrap();
    fresh.stop().unwrap();
    let cancelled = fresh.get(&second_binding, 4).unwrap();
    assert_eq!(cancelled.phase, wire::Phase::Cancelled);
    assert_eq!(cancelled.bytes, 4);
    assert!(!fresh.staging_retired());
    fresh
        .acknowledge_local(
            &binding.session,
            &binding.peer_account,
            &receipt,
            binding.profile,
        )
        .unwrap();
    fresh
        .acknowledge_local(
            &binding.session,
            &binding.peer_account,
            &receipt,
            binding.profile,
        )
        .unwrap();
    // A first ACK (including its lost-response retry) leaves the other exact
    // receipt and partial bytes owned; shared staging retires only after its ACK.
    assert!(fresh.unacknowledged());
    assert!(!fresh.staging_retired());
    assert_eq!(fresh.get(&second_binding, 4).unwrap(), cancelled);
    assert_eq!(
        fresh.receipts(),
        vec![(second_binding.clone(), cancelled.clone())]
    );
    assert_eq!(
        std::fs::read(fresh_stage.join(&second_stage).join("payload.partial")).unwrap(),
        &bytes[..4]
    );
    let remaining =
        inspect_recovery(&reopened.upload_root(&stop).unwrap(), fresh.staging_name()).unwrap();
    assert_eq!(remaining.saved_operations, 1);
    assert!(!temp.path().join(&partial_intent.name).exists());
    fresh
        .acknowledge_local(
            &second_binding.session,
            &second_binding.peer_account,
            &cancelled,
            second_binding.profile,
        )
        .unwrap();
    fresh
        .acknowledge_local(
            &second_binding.session,
            &second_binding.peer_account,
            &cancelled,
            second_binding.profile,
        )
        .unwrap();
    assert!(!fresh.unacknowledged());
    assert!(fresh.staging_retired());
    assert!(!fresh_stage.exists());
    assert_eq!(
        std::fs::read(temp.path().join(&next.name)).unwrap(),
        b"later local edit"
    );
    assert!(!fresh.not_admitted(&binding, 2)); // retired is never a no-IO refusal
    assert!(
        fresh
            .begin(
                binding.clone(),
                2,
                next,
                reopened.upload_root(&stop).unwrap()
            )
            .is_err()
    );
    // Remove only this fixture's empty private stage while its descriptor is
    // retained. mkdir now fails, after operation identity has already reserved.
    let mut failed = Store::prepare(reopened.upload_root(&stop).unwrap()).unwrap();
    failed.initialize().unwrap();
    let stage = failed.stage.as_ref().unwrap();
    stage.remove_file("owner.json").unwrap();
    failed.root.remove_dir(failed.staging_name()).unwrap();
    assert!(
        failed
            .begin(
                binding.clone(),
                3,
                intent,
                reopened.upload_root(&stop).unwrap()
            )
            .is_err()
    );
    assert_eq!(
        failed.get(&binding, 3).unwrap().phase,
        wire::Phase::RecoveryRequired
    );
    assert!(!failed.not_admitted(&binding, 3));
    failed.stop().unwrap();
    assert!(failed.unacknowledged());
    assert_eq!(
        std::fs::read(temp.path().join("New file.bin")).unwrap(),
        bytes
    );
    // V2 reserves the declared bytes without materializing the file in memory.
    // The Controller fixture owns the separate full >16MiB transfer assertion.
    let profile = wire::UploadProfile::streaming();
    let mut streamed = Store::prepare_for(reopened.upload_root(&stop).unwrap(), profile).unwrap();
    streamed.initialize().unwrap();
    let mut large_binding = binding.clone();
    large_binding.profile = profile;
    large_binding.session = "stream-session".into();
    let previous_binding_bytes = serde_json::to_vec(&large_binding).unwrap();
    assert!(
        !std::str::from_utf8(&previous_binding_bytes)
            .unwrap()
            .contains("max_chunk_bytes")
    );
    let restored_binding: Binding = serde_json::from_slice(&previous_binding_bytes).unwrap();
    assert_eq!(restored_binding, large_binding);
    assert_eq!(
        serde_json::to_vec(&restored_binding).unwrap(),
        previous_binding_bytes
    );
    let large = wire::Intent {
        parent: "root".into(),
        name: "streamed-large.bin".into(),
        size: wire::MAX_FILE_BYTES + 1,
        sha256: "a".repeat(64),
    };
    let mut mismatched = large_binding.clone();
    mismatched.profile = wire::UploadProfile::StreamV2 {
        limits: wire::UploadLimits {
            max_file_bytes: large.size,
            ..profile.limits()
        },
    };
    assert!(
        streamed
            .begin(
                mismatched,
                1,
                large.clone(),
                reopened.upload_root(&stop).unwrap()
            )
            .is_err()
    );
    assert!(streamed.receipts().is_empty());
    streamed
        .begin(
            large_binding.clone(),
            1,
            large.clone(),
            reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    streamed
        .chunk(
            &large_binding,
            1,
            0,
            bytes,
            &reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    let mut overflow = large.clone();
    overflow.name = "over-budget.bin".into();
    overflow.size = wire::MAX_RECEIVING_BYTES - large.size + 1;
    assert!(
        streamed
            .begin(
                large_binding.clone(),
                2,
                overflow,
                reopened.upload_root(&stop).unwrap()
            )
            .is_err()
    );
    assert_eq!(streamed.receipts().len(), 1);
    let report = inspect_recovery(
        &reopened.upload_root(&stop).unwrap(),
        streamed.staging_name(),
    )
    .unwrap();
    assert_eq!(report.saved_operations, 1);
    assert_eq!(report.records[0].profile, profile);
    assert_eq!(report.records[0].receipt.intent, large);
    assert_eq!(report.records[0].receipt.bytes, bytes.len() as u64);
    assert!(report.records[0].receipt.validate().is_err());
    report.records[0].receipt.validate_for(&profile).unwrap();
    let mut old_client = large_binding.clone();
    old_client.profile = wire::UploadProfile::LegacyV1;
    old_client.session = "old-client".into();
    assert!(
        streamed
            .begin(
                old_client.clone(),
                1,
                large,
                reopened.upload_root(&stop).unwrap()
            )
            .is_err()
    );
    let small = wire::Intent {
        parent: "root".into(),
        name: "old-client.bin".into(),
        size: 1,
        sha256: "b".repeat(64),
    };
    streamed
        .begin(
            old_client.clone(),
            1,
            small,
            reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    streamed.stop().unwrap();
    let originals = streamed.receipts();
    assert_eq!(originals.len(), 2);
    for (original, receipt) in originals {
        streamed
            .acknowledge_local(
                &original.session,
                &original.peer_account,
                &receipt,
                original.profile,
            )
            .unwrap();
    }
    assert!(streamed.staging_retired());
    assert!(!temp.path().join("streamed-large.bin").exists());
    // Exact requested chunk size survives durable storage/recovery. A Legacy
    // session on the same prepared owner must still reject a larger chunk.
    let mut samples = Vec::with_capacity(3);
    let mut measured_stage_retired = false;
    let mut measured_integrity_verified = false;
    // Keep the original failure and completed observations; this test-only
    // boundary reports partial evidence, then resumes the same assertion panic.
    let measured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let chunked_profile =
            wire::UploadProfile::streaming_with_chunk_bytes(wire::STREAM_CHUNK_BYTES).unwrap();
        let mut chunked =
            Store::prepare_for(reopened.upload_root(&stop).unwrap(), chunked_profile).unwrap();
        chunked.initialize().unwrap();
        let mut chunked_binding = binding.clone();
        chunked_binding.profile = chunked_profile;
        chunked_binding.session = "chunked-stream-session".into();
        let payload = vec![71; wire::STREAM_CHUNK_BYTES as usize + 1];
        let mut content = TransferDigest::default();
        content.update(&payload).unwrap();
        let chunked_intent = wire::Intent {
            parent: "root".into(),
            name: "chunked-new.bin".into(),
            size: payload.len() as u64,
            sha256: content.sha256(),
        };
        chunked
            .begin(
                chunked_binding.clone(),
                1,
                chunked_intent.clone(),
                reopened.upload_root(&stop).unwrap(),
            )
            .unwrap();
        assert!(
            chunked
                .chunk(
                    &chunked_binding,
                    1,
                    0,
                    &payload,
                    &reopened.upload_root(&stop).unwrap()
                )
                .is_err()
        );
        assert_eq!(chunked.get(&chunked_binding, 1).unwrap().bytes, 0);
        let validation_started = std::time::Instant::now();
        let parent = reopened.upload_root(&stop);
        let validation_us = validation_started.elapsed().as_micros();
        samples.push(serde_json::json!({
            "operation":"chunk","ordinal":0,"offset":0,"bytes":32768,
            "parent_validation_us":validation_us,"parent_error":parent.as_ref().err(),
            "operation_us":null,"operation_error":null,"operation_returned":false,
        }));
        let parent = parent.unwrap();
        let operation_started = std::time::Instant::now();
        let result = chunked.chunk(&chunked_binding, 1, 0, &payload[..32768], &parent);
        let operation_us = operation_started.elapsed().as_micros();
        drop(parent);
        samples[0]["operation_us"] = serde_json::json!(operation_us);
        samples[0]["operation_error"] = serde_json::json!(result.as_ref().err());
        samples[0]["operation_returned"] = serde_json::json!(true);
        let first = result.unwrap();
        let durable = inspect_recovery(
            &reopened.upload_root(&stop).unwrap(),
            chunked.staging_name(),
        )
        .unwrap();
        assert_eq!(durable.records[0].profile, chunked_profile);
        assert_eq!(durable.records[0].receipt, first);
        assert_eq!(first.bytes, 32768);
        let validation_started = std::time::Instant::now();
        let parent = reopened.upload_root(&stop);
        let validation_us = validation_started.elapsed().as_micros();
        samples.push(serde_json::json!({
            "operation":"chunk","ordinal":1,"offset":32768,"bytes":1,
            "parent_validation_us":validation_us,"parent_error":parent.as_ref().err(),
            "operation_us":null,"operation_error":null,"operation_returned":false,
        }));
        let parent = parent.unwrap();
        let operation_started = std::time::Instant::now();
        let result = chunked.chunk(&chunked_binding, 1, 32768, &payload[32768..], &parent);
        let operation_us = operation_started.elapsed().as_micros();
        drop(parent);
        samples[1]["operation_us"] = serde_json::json!(operation_us);
        samples[1]["operation_error"] = serde_json::json!(result.as_ref().err());
        samples[1]["operation_returned"] = serde_json::json!(true);
        result.unwrap();
        chunked
            .permit(&chunked_binding, 1)
            .unwrap()
            .admit()
            .unwrap();
        let validation_started = std::time::Instant::now();
        let parent = reopened.upload_root(&stop);
        let validation_us = validation_started.elapsed().as_micros();
        samples.push(serde_json::json!({
            "operation":"commit","ordinal":2,"offset":0,"bytes":32769,
            "parent_validation_us":validation_us,"parent_error":parent.as_ref().err(),
            "operation_us":null,"operation_error":null,"operation_returned":false,
        }));
        let parent = parent.unwrap();
        let operation_started = std::time::Instant::now();
        let result = chunked.commit(&chunked_binding, 1, &parent);
        let operation_us = operation_started.elapsed().as_micros();
        drop(parent);
        samples[2]["operation_us"] = serde_json::json!(operation_us);
        samples[2]["operation_error"] = serde_json::json!(result.as_ref().err());
        samples[2]["operation_returned"] = serde_json::json!(true);
        let committed = result.unwrap();
        assert_eq!(committed.phase, wire::Phase::Committed);
        assert_eq!(committed.bytes, payload.len() as u64);
        assert_eq!(committed.sha256, content.sha256());
        let mut legacy_binding = binding.clone();
        legacy_binding.session = "chunked-owner-legacy-client".into();
        let legacy_intent = wire::Intent {
            name: "legacy-chunk-limit.bin".into(),
            ..chunked_intent
        };
        chunked
            .begin(
                legacy_binding.clone(),
                1,
                legacy_intent,
                reopened.upload_root(&stop).unwrap(),
            )
            .unwrap();
        assert!(
            chunked
                .chunk(
                    &legacy_binding,
                    1,
                    0,
                    &payload[..32768],
                    &reopened.upload_root(&stop).unwrap()
                )
                .is_err()
        );
        assert_eq!(chunked.get(&legacy_binding, 1).unwrap().bytes, 0);
        chunked.stop().unwrap();
        for (original, receipt) in chunked.receipts() {
            chunked
                .acknowledge_local(
                    &original.session,
                    &original.peer_account,
                    &receipt,
                    original.profile,
                )
                .unwrap();
        }
        assert!(chunked.staging_retired());
        measured_stage_retired = true;
        assert_eq!(
            std::fs::read(temp.path().join("chunked-new.bin")).unwrap(),
            payload
        );
        assert!(!temp.path().join("legacy-chunk-limit.bin").exists());
        measured_integrity_verified = true;
    }));
    eprintln!(
        "folder_upload_store_samples={}",
        serde_json::json!({
            "schema":1,"unit":"microseconds","samples":samples,"expected_samples":3,
            "measured_stage_retired":measured_stage_retired,
            "measured_integrity_verified":measured_integrity_verified,"exercise_panicked":measured.is_err(),
            "semantics":"actual Store with unchanged 32KiB+1 fixture; separate existing upload_root validation; excludes blocking scheduling, owner locks, Provider, SDK and transport; no latency threshold or individual fsync attribution",
        })
    );
    if let Err(original) = measured {
        std::panic::resume_unwind(original);
    }
    // One actual Store owns both explicitly approved profiles. No receiving
    // quota/operation slots are duplicated by the alternative session profile.
    let approval = wire::UploadApproval::with_large_chunks();
    let mut dual = Store::prepare_approval(reopened.upload_root(&stop).unwrap(), approval).unwrap();
    dual.initialize().unwrap();
    let mut alternate = binding.clone();
    alternate.session = "alternate-session".into();
    alternate.profile = wire::UploadProfile::large_chunks();
    let mut base = alternate.clone();
    base.session = "base32-session".into();
    base.profile = approval.base();
    let data = vec![93; wire::LARGE_CHUNK_BYTES as usize + 1];
    let mut digest = TransferDigest::default();
    digest.update(&data).unwrap();
    let intent = wire::Intent {
        parent: "root".into(),
        name: "alternate-new.bin".into(),
        size: data.len() as u64,
        sha256: digest.sha256(),
    };
    dual.begin(
        alternate.clone(),
        1,
        intent.clone(),
        reopened.upload_root(&stop).unwrap(),
    )
    .unwrap();
    let mut rebound = alternate.clone();
    rebound.profile = base.profile;
    assert!(
        dual.chunk(
            &rebound,
            1,
            0,
            &data[..1],
            &reopened.upload_root(&stop).unwrap()
        )
        .is_err()
    );
    let first = dual
        .chunk(
            &alternate,
            1,
            0,
            &data[..wire::LARGE_CHUNK_BYTES as usize],
            &reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    let recovered =
        inspect_recovery(&reopened.upload_root(&stop).unwrap(), dual.staging_name()).unwrap();
    assert_eq!(recovered.records[0].profile, alternate.profile);
    assert_eq!(recovered.records[0].receipt, first);
    dual.chunk(
        &alternate,
        1,
        first.bytes,
        &data[wire::LARGE_CHUNK_BYTES as usize..],
        &reopened.upload_root(&stop).unwrap(),
    )
    .unwrap();
    dual.permit(&alternate, 1).unwrap().admit().unwrap();
    let committed = dual
        .commit(&alternate, 1, &reopened.upload_root(&stop).unwrap())
        .unwrap();
    assert_eq!(committed.phase, wire::Phase::Committed);
    assert_eq!(committed.sha256, digest.sha256());
    assert_eq!(committed.bytes, intent.size);
    let reserve = wire::Intent {
        name: "reserved-base.bin".into(),
        size: wire::MAX_RECEIVING_BYTES - intent.size,
        ..intent.clone()
    };
    dual.begin(
        base.clone(),
        1,
        reserve,
        reopened.upload_root(&stop).unwrap(),
    )
    .unwrap();
    let one = wire::Intent {
        name: "over-shared-budget.bin".into(),
        size: 1,
        ..intent.clone()
    };
    assert!(
        dual.begin(
            alternate.clone(),
            2,
            one,
            reopened.upload_root(&stop).unwrap()
        )
        .is_err()
    );
    assert_eq!(dual.receipts().len(), 2);
    for operation in 2..=7 {
        let empty = wire::Intent {
            name: format!("empty-{operation}.bin"),
            size: 0,
            ..intent.clone()
        };
        dual.begin(
            alternate.clone(),
            operation,
            empty,
            reopened.upload_root(&stop).unwrap(),
        )
        .unwrap();
    }
    let ninth = wire::Intent {
        name: "ninth-operation.bin".into(),
        size: 0,
        ..intent
    };
    assert!(
        dual.begin(base.clone(), 2, ninth, reopened.upload_root(&stop).unwrap())
            .is_err()
    );
    assert_eq!(dual.receipts().len(), wire::MAX_OPERATIONS);
    dual.stop().unwrap();
    let receipts = dual.receipts();
    assert_eq!(
        receipts
            .iter()
            .filter(|(_, receipt)| receipt.phase == wire::Phase::Committed)
            .count(),
        1
    );
    for (original, receipt) in receipts {
        dual.acknowledge_local(
            &original.session,
            &original.peer_account,
            &receipt,
            original.profile,
        )
        .unwrap();
    }
    assert!(dual.staging_retired());
    assert_eq!(
        std::fs::read(temp.path().join("alternate-new.bin")).unwrap(),
        data
    );
    assert!(!temp.path().join("reserved-base.bin").exists());
}
