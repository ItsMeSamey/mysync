//! Explicit, local-only retirement of a new-format, completely empty upload stage.
//! Deserialized records are evidence, never cleanup authority. Authority retains
//! the original ledger lock, selected root, stage lock and exact durable journal.
use super::{OwnerRecord, PREFIX, error, sync};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions, OpenOptionsExt};
use centeral_sdk::{live_folder_policy::FolderPolicyScope, live_folder_upload as wire};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const LEDGER_LIMIT: usize = 32768;
const LOCK: &str = "stage.lock";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
    pub birth_identity: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerBinding {
    pub account: String,
    pub namespace: String,
    pub directory: DirectoryIdentity,
    pub owner_lock: FileIdentity,
}
// No self digest: this is the immutable payload in owner.json. Its exact bytes
// are hashed only after serialization, and the digest goes in the host ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AnchorIdentity {
    pub scope: FolderPolicyScope,
    pub staging_name: String,
    pub approval: wire::UploadApproval,
    pub root: DirectoryIdentity,
    pub stage: DirectoryIdentity,
    pub stage_lock: FileIdentity,
    pub ledger: LedgerBinding,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryAnchor {
    pub scope: FolderPolicyScope,
    pub staging_name: String,
    pub approval: wire::UploadApproval,
    pub root: DirectoryIdentity,
    pub stage: DirectoryIdentity,
    pub stage_lock: FileIdentity,
    pub ledger: LedgerBinding,
    pub owner_record_sha256: String,
}
impl RecoveryAnchor {
    fn identity(&self) -> AnchorIdentity {
        AnchorIdentity {
            scope: self.scope.clone(),
            staging_name: self.staging_name.clone(),
            approval: self.approval,
            root: self.root.clone(),
            stage: self.stage.clone(),
            stage_lock: self.stage_lock.clone(),
            ledger: self.ledger.clone(),
        }
    }
    fn record(&self) -> Result<OwnerRecord, String> {
        owner_record(self.identity())
    }
    pub fn validate(&self) -> Result<(), String> {
        validate_identity(&self.identity())?;
        if !hex_id(&self.owner_record_sha256, 64)
            || sha(&serde_json::to_vec(&self.record()?).map_err(|_| error())?)
                != self.owner_record_sha256
        {
            return Err(error());
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetirementPhase {
    Prepared,
    CompletedLocal,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retirement {
    pub version: u16,
    pub operation: String,
    pub anchor: RecoveryAnchor,
    pub phase: RetirementPhase,
}
impl Retirement {
    pub fn validate(&self) -> Result<(), String> {
        self.anchor.validate()?;
        if self.version != 1 || !hex_id(&self.operation, 32) {
            return Err(error());
        }
        Ok(())
    }
}
fn hex_id(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn identity_observation(dir: &Dir) -> Result<Option<DirectoryIdentity>, String> {
    let meta = dir.dir_metadata().map_err(|_| error())?;
    let flags =
        rustix::fs::StatxFlags::BTIME | rustix::fs::StatxFlags::INO | rustix::fs::StatxFlags::TYPE;
    let value =
        rustix::fs::statx(dir, "", rustix::fs::AtFlags::EMPTY_PATH, flags).map_err(|_| error())?;
    let required = rustix::fs::StatxFlags::INO | rustix::fs::StatxFlags::TYPE;
    if !meta.is_dir()
        || value.stx_mask & required.bits() != required.bits()
        || value.stx_ino != meta.ino()
    {
        return Err(error());
    }
    // Only a successful statx observation explicitly lacking BTIME is the
    // typed unsupported case. IO/identity errors never select legacy fallback.
    if value.stx_mask & rustix::fs::StatxFlags::BTIME.bits() == 0 {
        return Ok(None);
    }
    if value.stx_btime.tv_nsec >= 1_000_000_000 {
        return Err(error());
    }
    // Identical root-binding calculation to the existing selected-root policy.
    let encoded = serde_json::to_vec(&(
        "linux-root-v1",
        value.stx_dev_major,
        value.stx_dev_minor,
        value.stx_ino,
        value.stx_btime.tv_sec,
        value.stx_btime.tv_nsec,
    ))
    .map_err(|_| error())?;
    Ok(Some(DirectoryIdentity {
        device: meta.dev(),
        inode: meta.ino(),
        birth_identity: sha(&encoded),
    }))
}
fn directory_identity(dir: &Dir) -> Result<DirectoryIdentity, String> {
    identity_observation(dir)?.ok_or_else(error)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecoveryAvailability {
    Available,
    UnsupportedIdentity,
}
pub(super) fn recovery_availability(
    root: &Dir,
    scope: &FolderPolicyScope,
    expected_durable_root: Option<&str>,
    ledger: &LedgerOwner,
) -> Result<RecoveryAvailability, String> {
    scope.validate().map_err(|_| error())?;
    let image = ledger.read()?;
    if image.value["account"].as_str() != Some(scope.account.as_str()) {
        return Err(error());
    }
    let root = identity_observation(root)?;
    let directory = identity_observation(&ledger.inner.directory)?;
    match (root.as_ref(), expected_durable_root) {
        (Some(root), Some(expected)) if root.birth_identity == expected => {}
        (None, None) => {}
        _ => return Err(error()),
    }
    Ok(if root.is_some() && directory.is_some() {
        RecoveryAvailability::Available
    } else {
        RecoveryAvailability::UnsupportedIdentity
    })
}
fn file_identity(file: &File) -> Result<FileIdentity, String> {
    let meta = file.metadata().map_err(|_| error())?;
    if !meta.is_file() {
        return Err(error());
    }
    Ok(FileIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    })
}
fn named_file(dir: &Dir, name: &str, identity: &FileIdentity) -> Result<(), String> {
    let meta = dir.symlink_metadata(name).map_err(|_| error())?;
    if !meta.is_file() || meta.dev() != identity.device || meta.ino() != identity.inode {
        return Err(error());
    }
    Ok(())
}
fn named_dir(
    dir: &Dir,
    name: &str,
    held: &Dir,
    identity: &DirectoryIdentity,
) -> Result<(), String> {
    let meta = dir.symlink_metadata(name).map_err(|_| error())?;
    if !meta.is_dir()
        || meta.dev() != identity.device
        || meta.ino() != identity.inode
        || directory_identity(held)? != *identity
    {
        return Err(error());
    }
    Ok(())
}
fn open_regular(dir: &Dir, name: &str, write: bool) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(write)
        .follow(FollowSymlinks::No)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let file = dir.open_with(name, &options).map_err(|_| error())?;
    let identity = file_identity(&file)?;
    named_file(dir, name, &identity)?;
    Ok(file)
}
fn bytes(file: &mut File, limit: usize) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(0)).map_err(|_| error())?;
    let mut data = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| error())?;
    if data.len() > limit {
        return Err(error());
    }
    Ok(data)
}
struct LedgerInner {
    directory: Dir,
    identity: FileIdentity,
    lock: std::fs::File,
    lock_identity: FileIdentity,
    #[cfg(test)]
    directory_barrier_failure: AtomicBool,
}
/// No Clone implementation and no raw-file constructor. Only explicit owned jobs
/// share this same acquired lock; opening a second owner must really acquire it.
pub struct LedgerOwner {
    inner: Arc<LedgerInner>,
}
impl LedgerOwner {
    pub fn acquire(directory: Dir) -> Result<Self, String> {
        let meta = directory.dir_metadata().map_err(|_| error())?;
        if !meta.is_dir() {
            return Err(error());
        }
        let identity = FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        };
        let lock = open_regular(&directory, "owner.lock", true)?;
        let lock_identity = file_identity(&lock)?;
        if lock.metadata().map_err(|_| error())?.len() != 0 {
            return Err(error());
        }
        let lock = lock.into_std();
        lock.try_lock()
            .map_err(|_| "Original requester still owns its journal".to_owned())?;
        named_file(&directory, "owner.lock", &lock_identity)?;
        let result = Self {
            inner: Arc::new(LedgerInner {
                directory,
                identity,
                lock,
                lock_identity,
                #[cfg(test)]
                directory_barrier_failure: AtomicBool::new(false),
            }),
        };
        result.check()?;
        Ok(result)
    }
    pub(crate) fn shared(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
    fn check(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as StdMetadataExt;
        let meta = self.inner.lock.metadata().map_err(|_| error())?;
        if !meta.is_file()
            || meta.len() != 0
            || StdMetadataExt::dev(&meta) != self.inner.lock_identity.device
            || StdMetadataExt::ino(&meta) != self.inner.lock_identity.inode
        {
            return Err(error());
        }
        let directory = self.inner.directory.dir_metadata().map_err(|_| error())?;
        if !directory.is_dir()
            || directory.dev() != self.inner.identity.device
            || directory.ino() != self.inner.identity.inode
        {
            return Err(error());
        }
        named_file(
            &self.inner.directory,
            "owner.lock",
            &self.inner.lock_identity,
        )
    }
    fn read(&self) -> Result<LedgerImage, String> {
        self.check()?;
        let mut file = open_regular(&self.inner.directory, "operations.json", false)?;
        let identity = file_identity(&file)?;
        let data = bytes(&mut file, LEDGER_LIMIT)?;
        let value: Value = serde_json::from_slice(&data).map_err(|_| error())?;
        if value.get("version").and_then(Value::as_u64) != Some(1)
            || !value
                .get("account")
                .and_then(Value::as_str)
                .is_some_and(|v| hex_id(v, 64))
            || !value
                .get("namespace")
                .and_then(Value::as_str)
                .is_some_and(|v| hex_id(v, 32))
        {
            return Err(error());
        }
        self.check()?;
        named_file(&self.inner.directory, "operations.json", &identity)?;
        if bytes(&mut file, LEDGER_LIMIT)? != data {
            return Err(error());
        }
        Ok(LedgerImage {
            file,
            identity,
            hash: sha(&data),
            data,
            value,
        })
    }
    fn binding(&self, account: &str) -> Result<LedgerBinding, String> {
        let image = self.read()?;
        if image.value["account"].as_str() != Some(account) {
            return Err(error());
        }
        Ok(LedgerBinding {
            account: account.into(),
            namespace: image.value["namespace"].as_str().ok_or_else(error)?.into(),
            directory: directory_identity(&self.inner.directory)?,
            owner_lock: self.inner.lock_identity.clone(),
        })
    }
    fn bound(&self, anchor: &RecoveryAnchor) -> Result<LedgerImage, String> {
        anchor.validate()?;
        if self.binding(&anchor.scope.account)? != anchor.ledger {
            return Err(error());
        }
        let image = self.read()?;
        validate_host(&image.value, anchor, false)?;
        Ok(image)
    }
    fn barrier(&self, image: &mut LedgerImage) -> Result<(), String> {
        self.check()?;
        named_file(&self.inner.directory, "operations.json", &image.identity)?;
        if bytes(&mut image.file, LEDGER_LIMIT)? != image.data {
            return Err(error());
        }
        image.file.sync_all().map_err(|_| error())?;
        #[cfg(test)]
        if self.inner.directory_barrier_failure.load(Ordering::Acquire) {
            return Err("Injected owned-ledger directory barrier failure".into());
        }
        sync(&self.inner.directory)?;
        self.check()?;
        named_file(&self.inner.directory, "operations.json", &image.identity)?;
        if bytes(&mut image.file, LEDGER_LIMIT)? != image.data {
            return Err(error());
        }
        Ok(())
    }
    pub fn prepare_retirement(
        &self,
        retirement: &Retirement,
        expected_full_journal_sha256: &str,
    ) -> Result<PreparedRetirement, String> {
        retirement.validate()?;
        if retirement.phase != RetirementPhase::Prepared {
            return Err(error());
        }
        let mut image = self.bound(&retirement.anchor)?;
        if image.hash != expected_full_journal_sha256
            || saved_retirement(&image.value)? != Some(retirement.clone())
        {
            return Err(error());
        }
        self.barrier(&mut image)?;
        Ok(PreparedRetirement {
            ledger: self.shared(),
            retirement: retirement.clone(),
            image: image.value,
            full_hash: image.hash,
        })
    }
    /// Recover only an already-written CompletedLocal tombstone under this
    /// actual ledger owner. The app's sole Completed writer requires a real
    /// RetiredStorage proof after root sync. This constructor neither opens a
    /// stage nor infers completion from missing files, paths or process IDs.
    pub fn recover_completed_retirement(
        &self,
        retirement: &Retirement,
        expected_full_journal_sha256: &str,
    ) -> Result<RecoveredCompletion, String> {
        retirement.validate()?;
        if retirement.phase != RetirementPhase::CompletedLocal
            || self.binding(&retirement.anchor.scope.account)? != retirement.anchor.ledger
        {
            return Err(error());
        }
        let mut image = self.read()?;
        validate_host(&image.value, &retirement.anchor, true)?;
        if image.hash != expected_full_journal_sha256
            || saved_retirement(&image.value)? != Some(retirement.clone())
        {
            return Err(error());
        }
        self.barrier(&mut image)?;
        Ok(RecoveredCompletion {
            retirement: retirement.clone(),
        })
    }
    /// On failure the caller retains the only storage proof and may retry the
    /// same completion barrier. The proof is consumed logically only on success.
    pub fn complete_retirement(
        &self,
        storage: &mut RetiredStorage,
        expected_full_journal_sha256: &str,
    ) -> Result<CompletedRetirement, String> {
        if storage.completed || !Arc::ptr_eq(&self.inner, &storage.ledger.inner) {
            return Err(error());
        }
        let mut completed = storage.retirement.clone();
        completed.phase = RetirementPhase::CompletedLocal;
        let mut expected = storage.prepared_image.clone();
        let host = expected
            .get_mut("host_upload")
            .and_then(Value::as_object_mut)
            .ok_or_else(error)?;
        host.insert(
            "local_retirement".into(),
            serde_json::to_value(&completed).map_err(|_| error())?,
        );
        host.insert("retired".into(), Value::Bool(true));
        let mut current = self.read()?;
        validate_host(&current.value, &completed.anchor, true)?;
        if current.hash != expected_full_journal_sha256 || current.value != expected {
            return Err(error());
        }
        self.barrier(&mut current)?;
        storage.completed = true;
        Ok(CompletedRetirement {
            retirement: completed,
        })
    }
}
struct LedgerImage {
    file: File,
    identity: FileIdentity,
    data: Vec<u8>,
    hash: String,
    value: Value,
}
pub struct PreparedRetirement {
    ledger: LedgerOwner,
    retirement: Retirement,
    image: Value,
    full_hash: String,
}
pub struct RetiredStorage {
    ledger: LedgerOwner,
    retirement: Retirement,
    prepared_image: Value,
    completed: bool,
}
impl RetiredStorage {
    pub fn retirement(&self) -> &Retirement {
        &self.retirement
    }
}
pub struct CompletedRetirement {
    retirement: Retirement,
}
impl CompletedRetirement {
    pub fn retirement(&self) -> &Retirement {
        &self.retirement
    }
}
/// Durable recovery of a completed journal, not reconstructed storage IO.
/// Intentionally distinct from the original mutation's CompletedRetirement.
pub struct RecoveredCompletion {
    retirement: Retirement,
}
impl RecoveredCompletion {
    pub fn retirement(&self) -> &Retirement {
        &self.retirement
    }
}
fn saved_retirement(value: &Value) -> Result<Option<Retirement>, String> {
    value
        .get("host_upload")
        .and_then(|h| h.get("local_retirement"))
        .filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| error()))
        .transpose()
}
fn normalized(value: &Value) -> Result<Value, String> {
    let mut value = value.clone();
    value
        .get_mut("host_upload")
        .and_then(Value::as_object_mut)
        .ok_or_else(error)?
        .remove("local_retirement");
    Ok(value)
}
fn validate_host(value: &Value, anchor: &RecoveryAnchor, retired: bool) -> Result<(), String> {
    let host = value
        .get("host_upload")
        .and_then(Value::as_object)
        .ok_or_else(error)?;
    let profile: wire::UploadProfile = host
        .get("profile")
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| error()))
        .transpose()?
        .unwrap_or_default();
    let alternate: Option<wire::UploadProfile> = host
        .get("alternate_profile")
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| error()))
        .transpose()?
        .flatten();
    if value["account"].as_str() != Some(anchor.ledger.account.as_str())
        || value["namespace"].as_str() != Some(anchor.ledger.namespace.as_str())
        || host.get("scope") != Some(&serde_json::to_value(&anchor.scope).map_err(|_| error())?)
        || profile != anchor.approval.base()
        || alternate != anchor.approval.alternate()
        || host.get("recovery_locator").and_then(Value::as_str)
            != Some(anchor.staging_name.as_str())
        || host.get("recovery_anchor") != Some(&serde_json::to_value(anchor).map_err(|_| error())?)
        || host.get("retired").and_then(Value::as_bool) != Some(retired)
        || host
            .get("consumed")
            .and_then(Value::as_array)
            .is_none_or(|v| !v.is_empty())
        || !host
            .get("local_path")
            .and_then(Value::as_str)
            .is_some_and(|p| std::path::Path::new(p).is_absolute())
    {
        return Err(error());
    }
    Ok(())
}
fn validate_identity(value: &AnchorIdentity) -> Result<(), String> {
    value.scope.validate().map_err(|_| error())?;
    value.approval.validate().map_err(|_| error())?;
    let nonce = value.staging_name.strip_prefix(PREFIX).ok_or_else(error)?;
    if !hex_id(nonce, 32)
        || value.root.device != value.stage.device
        || value.stage_lock.device != value.stage.device
        || value.ledger.account != value.scope.account
        || !hex_id(&value.ledger.namespace, 32)
        || [&value.root, &value.stage, &value.ledger.directory]
            .iter()
            .any(|v| !hex_id(&v.birth_identity, 64))
    {
        return Err(error());
    }
    Ok(())
}
fn owner_record(identity: AnchorIdentity) -> Result<OwnerRecord, String> {
    validate_identity(&identity)?;
    Ok(OwnerRecord {
        version: 2,
        device: identity.root.device,
        inode: identity.root.inode,
        nonce: identity
            .staging_name
            .strip_prefix(PREFIX)
            .ok_or_else(error)?
            .into(),
        anchor: Some(identity),
    })
}
pub(super) fn validate_record(
    root: &Dir,
    stage: &Dir,
    name: &str,
    record: &OwnerRecord,
) -> Result<(), String> {
    let identity = record.anchor.as_ref().ok_or_else(error)?;
    validate_identity(identity)?;
    if record.version != 2
        || record.device != identity.root.device
        || record.inode != identity.root.inode
        || format!("{PREFIX}{}", record.nonce) != name
        || identity.staging_name != name
        || directory_identity(root)? != identity.root
    {
        return Err(error());
    }
    named_dir(root, name, stage, &identity.stage)?;
    named_file(stage, LOCK, &identity.stage_lock)
}
pub(super) struct StageLock {
    file: std::fs::File,
    identity: FileIdentity,
}
impl StageLock {
    fn open(stage: &Dir, create: bool) -> Result<Self, String> {
        if create {
            let mut options = OpenOptions::new();
            options
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .follow(FollowSymlinks::No);
            let file = stage.open_with(LOCK, &options).map_err(|_| error())?;
            let identity = file_identity(&file)?;
            let file = file.into_std();
            file.try_lock().map_err(|_| error())?;
            file.sync_all().map_err(|_| error())?;
            sync(stage)?;
            let result = Self { file, identity };
            result.check(stage)?;
            Ok(result)
        } else {
            let file = open_regular(stage, LOCK, true)?;
            let identity = file_identity(&file)?;
            let file = file.into_std();
            file.try_lock()
                .map_err(|_| "Original upload still owns its staging lock".to_owned())?;
            let result = Self { file, identity };
            result.check(stage)?;
            Ok(result)
        }
    }
    pub(super) fn check(&self, stage: &Dir) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as StdMetadataExt;
        let meta = self.file.metadata().map_err(|_| error())?;
        if !meta.is_file()
            || meta.len() != 0
            || StdMetadataExt::dev(&meta) != self.identity.device
            || StdMetadataExt::ino(&meta) != self.identity.inode
        {
            return Err(error());
        }
        named_file(stage, LOCK, &self.identity)
    }
}
pub(super) struct RecoverableStore {
    scope: FolderPolicyScope,
    root: DirectoryIdentity,
    ledger: LedgerOwner,
    pub(super) lock: Option<StageLock>,
    pub(super) anchor: Option<RecoveryAnchor>,
    pub(super) lock_removed: bool,
}
impl RecoverableStore {
    pub(super) fn prepare(
        root: &Dir,
        scope: FolderPolicyScope,
        expected_durable_root: &str,
        ledger: &LedgerOwner,
    ) -> Result<Self, String> {
        scope.validate().map_err(|_| error())?;
        let root = directory_identity(root)?;
        if root.birth_identity != expected_durable_root {
            return Err(error());
        }
        ledger.binding(&scope.account)?;
        Ok(Self {
            scope,
            root,
            ledger: ledger.shared(),
            lock: None,
            anchor: None,
            lock_removed: false,
        })
    }
    pub(super) fn initialize(
        &mut self,
        root: &Dir,
        stage: &Dir,
        name: &str,
        approval: wire::UploadApproval,
    ) -> Result<OwnerRecord, String> {
        if self.lock.is_some() || self.anchor.is_some() {
            return Err(error());
        }
        if directory_identity(root)? != self.root {
            return Err(error());
        }
        self.lock = Some(StageLock::open(stage, true)?);
        let identity = AnchorIdentity {
            scope: self.scope.clone(),
            staging_name: name.into(),
            approval,
            root: self.root.clone(),
            stage: directory_identity(stage)?,
            stage_lock: self.lock.as_ref().ok_or_else(error)?.identity.clone(),
            ledger: self.ledger.binding(&self.scope.account)?,
        };
        let record = owner_record(identity.clone())?;
        let digest = sha(&serde_json::to_vec(&record).map_err(|_| error())?);
        self.anchor = Some(RecoveryAnchor {
            scope: identity.scope,
            staging_name: identity.staging_name,
            approval: identity.approval,
            root: identity.root,
            stage: identity.stage,
            stage_lock: identity.stage_lock,
            ledger: identity.ledger,
            owner_record_sha256: digest,
        });
        Ok(record)
    }
    pub(super) fn validate_current(
        &self,
        root: &Dir,
        stage: &Dir,
        name: &str,
    ) -> Result<(), String> {
        let anchor = self.anchor.as_ref().ok_or_else(error)?;
        if name != anchor.staging_name || directory_identity(root)? != anchor.root {
            return Err(error());
        }
        named_dir(root, name, stage, &anchor.stage)?;
        self.lock.as_ref().ok_or_else(error)?.check(stage)?;
        self.ledger.check()?;
        let mut owner = open_regular(stage, "owner.json", false)?;
        let data = bytes(&mut owner, super::MAX_JOURNAL)?;
        if data != serde_json::to_vec(&anchor.record()?).map_err(|_| error())?
            || sha(&data) != anchor.owner_record_sha256
        {
            return Err(error());
        }
        Ok(())
    }
    pub(super) fn remove_lock(&mut self, stage: &Dir) -> Result<(), String> {
        if self.lock_removed {
            return match stage.symlink_metadata(LOCK) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(error()),
            };
        }
        self.lock.as_ref().ok_or_else(error)?.check(stage)?;
        stage.remove_file(LOCK).map_err(|_| error())?;
        self.lock_removed = true;
        Ok(())
    }
}
/// A non-Clone owner exists before any retirement mutation. All failure paths
/// retain its descriptors and proof; none reconstruct missing cold metadata.
pub(crate) struct EmptyStageOwner {
    root: Dir,
    stage: Dir,
    lock: StageLock,
    owner_file: File,
    owner_identity: FileIdentity,
    owner_bytes: Vec<u8>,
    ledger: LedgerOwner,
    anchor: RecoveryAnchor,
    baseline: Value,
    pending: Option<Retirement>,
    prepared: Option<PreparedRetirement>,
    owner_removed: bool,
    lock_removed: bool,
    stage_removed: bool,
}
impl EmptyStageOwner {
    pub(crate) fn open(
        root: Dir,
        anchor: RecoveryAnchor,
        ledger: &LedgerOwner,
    ) -> Result<Self, String> {
        anchor.validate()?;
        if directory_identity(&root)? != anchor.root {
            return Err(error());
        }
        let stage = root
            .open_dir_nofollow(&anchor.staging_name)
            .map_err(|_| error())?;
        named_dir(&root, &anchor.staging_name, &stage, &anchor.stage)?;
        // Never create a missing lock. A late opener must reread owner.json only
        // after acquiring the existing lock, so unlink cannot admit a new owner.
        let lock = StageLock::open(&stage, false)?;
        if lock.identity != anchor.stage_lock {
            return Err(error());
        }
        let mut owner_file = open_regular(&stage, "owner.json", false)?;
        let owner_identity = file_identity(&owner_file)?;
        let owner_bytes = bytes(&mut owner_file, super::MAX_JOURNAL)?;
        let record: OwnerRecord = serde_json::from_slice(&owner_bytes).map_err(|_| error())?;
        validate_record(&root, &stage, &anchor.staging_name, &record)?;
        if record.anchor.as_ref() != Some(&anchor.identity())
            || sha(&owner_bytes) != anchor.owner_record_sha256
            || owner_bytes != serde_json::to_vec(&anchor.record()?).map_err(|_| error())?
        {
            return Err(error());
        }
        let image = ledger.bound(&anchor)?;
        let pending = saved_retirement(&image.value)?;
        if let Some(value) = &pending {
            value.validate()?;
            if value.anchor != anchor || value.phase != RetirementPhase::Prepared {
                return Err(error());
            }
        }
        let result = Self {
            root,
            stage,
            lock,
            owner_file,
            owner_identity,
            owner_bytes,
            ledger: ledger.shared(),
            anchor,
            baseline: normalized(&image.value)?,
            pending,
            prepared: None,
            owner_removed: false,
            lock_removed: false,
            stage_removed: false,
        };
        result.check_inventory()?;
        Ok(result)
    }
    pub(crate) fn pending_retirement(&self) -> Option<Retirement> {
        self.pending.clone()
    }
    fn check_inventory(&self) -> Result<(), String> {
        if directory_identity(&self.root)? != self.anchor.root {
            return Err(error());
        }
        if self.stage_removed {
            return match self.root.symlink_metadata(&self.anchor.staging_name) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(error()),
            };
        }
        named_dir(
            &self.root,
            &self.anchor.staging_name,
            &self.stage,
            &self.anchor.stage,
        )?;
        let expected: std::collections::BTreeSet<String> = [
            (!self.owner_removed, "owner.json"),
            (!self.lock_removed, LOCK),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, name)| name.to_owned())
        .collect();
        let mut names = std::collections::BTreeSet::new();
        for entry in self.stage.entries().map_err(|_| error())? {
            let name = entry
                .map_err(|_| error())?
                .file_name()
                .into_string()
                .map_err(|_| error())?;
            // At most two recognized metadata entries. Refuse the first unknown
            // or duplicate entry rather than enumerate an unbounded directory.
            if names.len() >= 2 || !expected.contains(&name) || !names.insert(name) {
                return Err(error());
            }
        }
        if names != expected {
            return Err(error());
        }
        if !self.owner_removed {
            named_file(&self.stage, "owner.json", &self.owner_identity)?;
            if file_identity(&self.owner_file)? != self.owner_identity {
                return Err(error());
            }
        }
        if !self.lock_removed {
            self.lock.check(&self.stage)?;
        }
        Ok(())
    }
    pub(crate) fn retire(
        &mut self,
        prepared: PreparedRetirement,
        stop: &AtomicBool,
    ) -> Result<RetiredStorage, String> {
        if !Arc::ptr_eq(&self.ledger.inner, &prepared.ledger.inner)
            || prepared.retirement.anchor != self.anchor
            || normalized(&prepared.image)? != self.baseline
            || self
                .pending
                .as_ref()
                .is_some_and(|p| p != &prepared.retirement)
            || self.prepared.as_ref().is_some_and(|p| {
                p.retirement != prepared.retirement || p.full_hash != prepared.full_hash
            })
        {
            return Err(error());
        }
        self.pending = Some(prepared.retirement.clone());
        self.prepared = Some(prepared); // retained before the first unlink
        let proof = self.prepared.as_ref().ok_or_else(error)?;
        let mut image = self.ledger.bound(&self.anchor)?;
        if image.hash != proof.full_hash || image.value != proof.image {
            return Err(error());
        }
        self.ledger.barrier(&mut image)?;
        self.check_inventory()?;
        if !self.owner_removed
            && !self.lock_removed
            && !self.stage_removed
            && stop.load(Ordering::Acquire)
        {
            return Err("Empty-stage recovery was cancelled before mutation".into());
        }
        // Cancellation after this point cannot relabel an entered mutation. A
        // failure retains this exact progress and these original descriptors.
        if !self.owner_removed {
            if bytes(&mut self.owner_file, super::MAX_JOURNAL)? != self.owner_bytes {
                return Err(error());
            }
            self.check_inventory()?;
            self.stage.remove_file("owner.json").map_err(|_| error())?;
            self.owner_removed = true;
        }
        if !self.lock_removed {
            self.check_inventory()?;
            self.stage.remove_file(LOCK).map_err(|_| error())?;
            self.lock_removed = true;
        }
        if !self.stage_removed {
            self.check_inventory()?;
            sync(&self.stage)?;
            self.root
                .remove_dir(&self.anchor.staging_name)
                .map_err(|_| error())?;
            self.stage_removed = true;
        }
        self.check_inventory()?;
        sync(&self.root)?;
        let proof = self.prepared.as_ref().ok_or_else(error)?;
        Ok(RetiredStorage {
            ledger: self.ledger.shared(),
            retirement: proof.retirement.clone(),
            prepared_image: proof.image.clone(),
            completed: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::Store;
    use super::*;
    use centeral_sdk::{live_folder_policy::FolderPolicyTarget, protocol::ResourceKey};
    use serde_json::json;

    fn dir(path: &std::path::Path) -> Dir {
        Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap()
    }
    fn save(ledger: &LedgerOwner, value: &Value) -> String {
        super::super::persist_json(&ledger.inner.directory, "operations.json", value).unwrap();
        sha(&serde_json::to_vec(value).unwrap())
    }
    // Synthetic owned directories only. The actual Store creates/locks the
    // stage; this fixture does not manufacture an owner record or Prepared proof.
    fn fixture() -> (tempfile::TempDir, LedgerOwner, Store, Value, RecoveryAnchor) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("root")).unwrap();
        std::fs::create_dir(temp.path().join("ledger")).unwrap();
        std::fs::File::create(temp.path().join("ledger/owner.lock")).unwrap();
        let ledger = LedgerOwner::acquire(dir(&temp.path().join("ledger"))).unwrap();
        let mut value = json!({"version":1, "account":"a".repeat(64), "namespace":"d".repeat(32),
            "sequence":0, "pending":false, "destination":null});
        save(&ledger, &value);
        let root = dir(&temp.path().join("root"));
        let physical_binding = directory_identity(&root).unwrap().birth_identity;
        let scope = FolderPolicyScope {
            target: FolderPolicyTarget {
                provider_instance: "owned-provider".into(),
                export_id: "owned-export".into(),
                export_revision: 1,
            },
            account: "a".repeat(64),
            device: "b".repeat(64),
            public_key: "c".repeat(64),
            resource: ResourceKey {
                app_id: "owned.upload".into(),
                resource_id: "folder".into(),
            },
            root_binding: sha(b"owned authorization scope, separate from the physical directory"),
        };
        assert_ne!(scope.root_binding, physical_binding);
        let approval = wire::UploadApproval::single(wire::UploadProfile::LegacyV1).unwrap();
        let mut store =
            Store::prepare_recoverable(root, approval, scope, Some(&physical_binding), &ledger)
                .unwrap();
        store.initialize().unwrap();
        let anchor = store.recovery_anchor().unwrap();
        value["host_upload"] = json!({"profile":approval.base(), "scope":anchor.scope,
            "local_path":temp.path().join("root"), "policy":null, "policy_revision":null,
            "recovery_locator":anchor.staging_name, "recovery_anchor":anchor,
            "consumed":[], "retired":false});
        save(&ledger, &value);
        (temp, ledger, store, value, anchor)
    }
    fn prepared(anchor: &RecoveryAnchor) -> Retirement {
        Retirement {
            version: 1,
            operation: "e".repeat(32),
            anchor: anchor.clone(),
            phase: RetirementPhase::Prepared,
        }
    }

    #[test]
    fn empty_stage_cold_reopen_requires_real_durable_prepared_and_completion() {
        let (temp, ledger, store, mut value, anchor) = fixture();
        let original = value.clone();
        // Dropping the unstarted synthetic Store models process loss, not Stop
        // or a claim that any production/remote owner has acknowledged cleanup.
        drop(store);
        drop(ledger);
        let ledger = LedgerOwner::acquire(dir(&temp.path().join("ledger"))).unwrap();
        let mut owner =
            EmptyStageOwner::open(dir(&temp.path().join("root")), anchor.clone(), &ledger).unwrap();
        assert!(owner.pending_retirement().is_none());
        let retirement = prepared(&anchor);
        assert!(
            ledger
                .prepare_retirement(&retirement, &sha(&serde_json::to_vec(&value).unwrap()))
                .is_err()
        );
        value["host_upload"]["local_retirement"] = serde_json::to_value(&retirement).unwrap();
        let hash = save(&ledger, &value);
        let mut premature_completion = retirement.clone();
        premature_completion.phase = RetirementPhase::CompletedLocal;
        assert!(
            ledger
                .recover_completed_retirement(&premature_completion, &hash)
                .is_err()
        );
        assert_eq!(ledger.read().unwrap().value, value); // actual Prepared is not Completed
        // Per-owned-ledger injected persistence failure after the real file
        // sync, before the directory barrier; not an observed OS fsync failure.
        ledger
            .inner
            .directory_barrier_failure
            .store(true, Ordering::Release);
        assert!(ledger.prepare_retirement(&retirement, &hash).is_err());
        assert_eq!(ledger.read().unwrap().value, value);
        owner.check_inventory().unwrap();
        assert!(
            temp.path()
                .join("root")
                .join(&anchor.staging_name)
                .join("owner.json")
                .exists()
        );
        ledger
            .inner
            .directory_barrier_failure
            .store(false, Ordering::Release);
        let proof = ledger.prepare_retirement(&retirement, &hash).unwrap();
        let mut storage = owner.retire(proof, &AtomicBool::new(false)).unwrap();
        assert!(!temp.path().join("root").join(&anchor.staging_name).exists());
        assert_eq!(storage.retirement(), &retirement);
        assert!(ledger.complete_retirement(&mut storage, &hash).is_err());
        assert!(!storage.completed);
        let mut completed = retirement.clone();
        completed.phase = RetirementPhase::CompletedLocal;
        value["host_upload"]["local_retirement"] = serde_json::to_value(&completed).unwrap();
        value["host_upload"]["retired"] = Value::Bool(true);
        let hash = save(&ledger, &value);
        assert!(
            ledger
                .complete_retirement(&mut storage, &"0".repeat(64))
                .is_err()
        );
        assert!(!storage.completed); // failed admission retains this exact proof
        ledger
            .inner
            .directory_barrier_failure
            .store(true, Ordering::Release);
        assert!(ledger.complete_retirement(&mut storage, &hash).is_err());
        assert!(!storage.completed); // no Completed proof before both barriers
        assert_eq!(ledger.read().unwrap().value, value);
        ledger
            .inner
            .directory_barrier_failure
            .store(false, Ordering::Release);
        let receipt = ledger.complete_retirement(&mut storage, &hash).unwrap();
        assert_eq!(receipt.retirement(), &completed);
        assert!(storage.completed);
        assert!(ledger.complete_retirement(&mut storage, &hash).is_err());
        let mut restored = ledger.read().unwrap().value;
        restored["host_upload"]
            .as_object_mut()
            .unwrap()
            .remove("local_retirement");
        restored["host_upload"]["retired"] = Value::Bool(false);
        assert_eq!(restored, original); // every other account/row/sequence field
        // Model a normal cold ledger reopen after a real storage-derived
        // Completed write. All original shared lock owners must actually drop.
        drop(storage);
        drop(owner);
        drop(ledger);
        let ledger = LedgerOwner::acquire(dir(&temp.path().join("ledger"))).unwrap();
        assert!(
            ledger
                .recover_completed_retirement(&retirement, &hash)
                .is_err()
        );
        assert!(
            ledger
                .recover_completed_retirement(&completed, &"0".repeat(64))
                .is_err()
        );
        let mut other_operation = completed.clone();
        other_operation.operation = "f".repeat(32);
        assert!(
            ledger
                .recover_completed_retirement(&other_operation, &hash)
                .is_err()
        );
        ledger
            .inner
            .directory_barrier_failure
            .store(true, Ordering::Release);
        assert!(
            ledger
                .recover_completed_retirement(&completed, &hash)
                .is_err()
        );
        assert_eq!(ledger.read().unwrap().value, value);
        ledger
            .inner
            .directory_barrier_failure
            .store(false, Ordering::Release);
        let recovered = ledger
            .recover_completed_retirement(&completed, &hash)
            .unwrap();
        assert_eq!(recovered.retirement(), &completed);
        assert_eq!(ledger.read().unwrap().value, value);
    }

    #[test]
    fn retained_locks_legacy_nonempty_and_changed_identity_never_authorize_cold_retirement() {
        let (temp, ledger, store, value, anchor) = fixture();
        let root_path = temp.path().join("root");
        let names_before = std::fs::read_dir(&root_path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let mut wrong_binding = anchor.root.birth_identity.clone();
        wrong_binding.replace_range(
            ..1,
            if anchor.root.birth_identity.starts_with('0') {
                "1"
            } else {
                "0"
            },
        );
        assert!(
            Store::prepare_recoverable(
                dir(&root_path),
                anchor.approval,
                anchor.scope.clone(),
                Some(&wrong_binding),
                &ledger
            )
            .is_err()
        );
        assert!(
            Store::prepare_recoverable(
                dir(&root_path),
                anchor.approval,
                anchor.scope.clone(),
                None,
                &ledger
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_dir(&root_path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>(),
            names_before
        );
        assert_eq!(ledger.read().unwrap().value, value);
        // The prepared physical identity remains binding until initialization,
        // before even the new stage lock may be created.
        let mut prepared = RecoverableStore::prepare(
            &dir(&root_path),
            anchor.scope.clone(),
            &anchor.root.birth_identity,
            &ledger,
        )
        .unwrap();
        let other_root = temp.path().join("other-root");
        std::fs::create_dir(&other_root).unwrap();
        std::fs::create_dir(other_root.join(&anchor.staging_name)).unwrap();
        assert!(
            prepared
                .initialize(
                    &dir(&other_root),
                    &dir(&other_root.join(&anchor.staging_name)),
                    &anchor.staging_name,
                    anchor.approval
                )
                .is_err()
        );
        assert!(!other_root.join(&anchor.staging_name).join(LOCK).exists());
        assert!(prepared.lock.is_none() && prepared.anchor.is_none());
        drop(prepared);
        assert!(LedgerOwner::acquire(dir(&temp.path().join("ledger"))).is_err());
        assert!(EmptyStageOwner::open(dir(&root_path), anchor.clone(), &ledger).is_err());
        assert!(
            root_path
                .join(&anchor.staging_name)
                .join("owner.json")
                .exists()
        );
        drop(store);
        let mut wrong_root = anchor.clone();
        wrong_root.root.birth_identity = wrong_binding;
        wrong_root.owner_record_sha256 =
            sha(&serde_json::to_vec(&wrong_root.record().unwrap()).unwrap());
        assert!(EmptyStageOwner::open(dir(&root_path), wrong_root, &ledger).is_err());
        let mut wrong_scope = anchor.clone();
        wrong_scope.scope.root_binding.replace_range(
            ..1,
            if anchor.scope.root_binding.starts_with('0') {
                "1"
            } else {
                "0"
            },
        );
        wrong_scope.owner_record_sha256 =
            sha(&serde_json::to_vec(&wrong_scope.record().unwrap()).unwrap());
        assert!(EmptyStageOwner::open(dir(&root_path), wrong_scope, &ledger).is_err());
        assert_eq!(ledger.read().unwrap().value, value);
        let mut wrong = anchor.clone();
        wrong.stage.inode += 1;
        wrong.owner_record_sha256 = sha(&serde_json::to_vec(&wrong.record().unwrap()).unwrap());
        assert!(EmptyStageOwner::open(dir(&root_path), wrong, &ledger).is_err());
        std::fs::write(
            root_path.join(&anchor.staging_name).join("unexpected"),
            b"owned test payload",
        )
        .unwrap();
        assert!(EmptyStageOwner::open(dir(&root_path), anchor.clone(), &ledger).is_err());
        assert_eq!(
            std::fs::read(root_path.join(&anchor.staging_name).join("unexpected")).unwrap(),
            b"owned test payload"
        );
        std::fs::remove_file(root_path.join(&anchor.staging_name).join("unexpected")).unwrap();
        let mut legacy = Store::prepare(dir(&root_path)).unwrap();
        legacy.initialize().unwrap();
        let legacy_name = legacy.staging_name().to_owned();
        assert!(legacy.recovery_anchor().is_none());
        assert!(super::super::private_stage(&dir(&root_path), &legacy_name).unwrap());
        assert_eq!(
            super::super::inspect_recovery(&dir(&root_path), &legacy_name)
                .unwrap()
                .saved_operations,
            0
        );
        let mut forged = anchor.clone();
        forged.staging_name = legacy_name.clone();
        forged.stage = directory_identity(&dir(&root_path.join(&legacy_name))).unwrap();
        forged.owner_record_sha256 = sha(&serde_json::to_vec(&forged.record().unwrap()).unwrap());
        assert!(EmptyStageOwner::open(dir(&root_path), forged, &ledger).is_err());
        assert!(root_path.join(&legacy_name).join("owner.json").exists());
        legacy.stop().unwrap(); // unchanged original v1 owner may retire itself
        assert!(!root_path.join(&legacy_name).exists());
        let owner = EmptyStageOwner::open(dir(&root_path), anchor, &ledger).unwrap();
        drop(owner); // observation alone does not remove anything
    }

    #[test]
    fn changed_journal_cancel_and_missing_cold_metadata_preserve_unresolved_state() {
        let (temp, ledger, store, mut value, anchor) = fixture();
        drop(store);
        let root_path = temp.path().join("root");
        let mut owner = EmptyStageOwner::open(dir(&root_path), anchor.clone(), &ledger).unwrap();
        let retirement = prepared(&anchor);
        value["host_upload"]["local_retirement"] = serde_json::to_value(&retirement).unwrap();
        let original_hash = save(&ledger, &value);
        let proof = ledger
            .prepare_retirement(&retirement, &original_hash)
            .unwrap();
        let mut changed = value.clone();
        changed["sequence"] = json!(1);
        save(&ledger, &changed);
        assert!(owner.retire(proof, &AtomicBool::new(false)).is_err());
        assert!(
            root_path
                .join(&anchor.staging_name)
                .join("owner.json")
                .exists()
        );
        assert!(root_path.join(&anchor.staging_name).join(LOCK).exists());
        // Even a new durable proof of a different complete image cannot override
        // the image admitted by this original owner.
        let changed_hash = sha(&serde_json::to_vec(&changed).unwrap());
        let changed_proof = ledger
            .prepare_retirement(&retirement, &changed_hash)
            .unwrap();
        assert!(
            owner
                .retire(changed_proof, &AtomicBool::new(false))
                .is_err()
        );
        assert_eq!(save(&ledger, &value), original_hash);
        let proof = ledger
            .prepare_retirement(&retirement, &original_hash)
            .unwrap();
        assert!(owner.retire(proof, &AtomicBool::new(true)).is_err());
        assert!(
            root_path
                .join(&anchor.staging_name)
                .join("owner.json")
                .exists()
        );
        drop(owner);
        // Synthetic cold partial-removal facts are never inferred as completion.
        std::fs::remove_file(root_path.join(&anchor.staging_name).join("owner.json")).unwrap();
        assert!(EmptyStageOwner::open(dir(&root_path), anchor.clone(), &ledger).is_err());
        assert!(root_path.join(&anchor.staging_name).join(LOCK).exists());
        std::fs::remove_file(root_path.join(&anchor.staging_name).join(LOCK)).unwrap();
        std::fs::remove_dir(root_path.join(&anchor.staging_name)).unwrap();
        assert!(EmptyStageOwner::open(dir(&root_path), anchor, &ledger).is_err());
        assert_eq!(ledger.read().unwrap().value, value);
        // Distinct missing-lock fact with the real v2 owner still present. Use
        // another owned fixture rather than recreate/rebind a historical lock.
        let (other, other_ledger, other_store, other_value, other_anchor) = fixture();
        drop(other_store);
        let other_root = other.path().join("root");
        let other_stage = other_root.join(&other_anchor.staging_name);
        let owner_before = std::fs::read(other_stage.join("owner.json")).unwrap();
        std::fs::remove_file(other_stage.join(LOCK)).unwrap();
        assert!(EmptyStageOwner::open(dir(&other_root), other_anchor, &other_ledger).is_err());
        assert_eq!(
            std::fs::read(other_stage.join("owner.json")).unwrap(),
            owner_before
        );
        assert!(!other_stage.join(LOCK).exists());
        assert_eq!(other_ledger.read().unwrap().value, other_value);
    }
}
