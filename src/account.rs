//! GUI adapter around the reusable account provider.

use centeral_core::AccountStore;
use peeroxide::KeyPair;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(feature = "local-account")]
fn account_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.config_dir().join("centeral").join("account.json"))
        .unwrap_or_else(|| PathBuf::from("./account.json"))
}

#[cfg(feature = "local-account")]
pub(crate) fn store() -> AccountStore {
    AccountStore::new(account_path())
}

#[cfg(feature = "local-account")]
pub fn create_account() -> Result<KeyPair, String> {
    let store = store();
    let data_root = default_data_root();
    let guard = lock_enrollment(&store)?;
    recover_pending_enrollment_locked(&guard, &store, &data_root, None)?;
    let identity = store.create().map_err(|error| error.to_string())?;
    ensure_account_device(&data_root, &identity)?;
    Ok(identity.keypair())
}

#[cfg(feature = "local-account")]
pub fn load_keypair() -> Result<Option<KeyPair>, String> {
    let store = store();
    if !store.exists() {
        return Ok(None);
    }
    store
        .load()
        .map(|identity| Some(identity.keypair()))
        .map_err(|error| error.to_string())
}

#[cfg(feature = "local-account")]
fn default_data_root() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().join("centeral"))
        .unwrap_or_else(|| PathBuf::from("./data"))
}

/// Resume only a previously approved local enrollment before loading credentials.
#[cfg(feature = "local-account")]
pub fn load_keypair_at(data_root: &Path) -> Result<Option<KeyPair>, String> {
    let store = store();
    load_keypair_in(&store, data_root)
}

#[cfg(feature = "local-account")]
pub(crate) fn load_keypair_in(
    store: &AccountStore,
    data_root: &Path,
) -> Result<Option<KeyPair>, String> {
    let guard = lock_enrollment(store)?;
    recover_pending_enrollment_locked(&guard, store, data_root, None)?;
    if !store.exists() {
        return Ok(None);
    }
    let identity = store.load().map_err(|error| error.to_string())?;
    ensure_account_device(data_root, &identity)?;
    Ok(Some(identity.keypair()))
}

#[cfg(feature = "local-account")]
fn ensure_account_device(
    data_root: &Path,
    identity: &centeral_core::Identity,
) -> Result<(), String> {
    let root = data_root.join("accounts").join(identity.public_key_hex());
    ensure_device_identity(&root).map(|_| ())
}

#[cfg(feature = "local-account")]
pub fn restore_from_seed_hex(value: &str) -> Result<KeyPair, String> {
    restore_from_seed_hex_with_recovery(value).map_err(|error| error.into_parts().0)
}

#[cfg(feature = "local-account")]
#[derive(Debug)]
pub(crate) enum RestoreFailure {
    // This does not assert absence: a pre-existing enrollment may still be pending.
    Unconfirmed(String),
    AccountSaved(String),
}

#[cfg(feature = "local-account")]
impl RestoreFailure {
    pub(crate) fn into_parts(self) -> (String, bool) {
        match self {
            Self::Unconfirmed(message) => (message, false),
            Self::AccountSaved(message) => (message, true),
        }
    }
}

#[cfg(feature = "local-account")]
pub(crate) fn restore_from_seed_hex_with_recovery(value: &str) -> Result<KeyPair, RestoreFailure> {
    restore_from_seed_hex_in(&store(), &default_data_root(), value)
}

#[cfg(feature = "local-account")]
pub(crate) fn restore_from_seed_hex_in(
    store: &AccountStore,
    data_root: &Path,
    value: &str,
) -> Result<KeyPair, RestoreFailure> {
    let bytes = hex::decode(value).map_err(|error| {
        RestoreFailure::Unconfirmed(format!("Invalid hex. Use 64 characters.\n{error}"))
    })?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| RestoreFailure::Unconfirmed("Use exactly 64 hex characters.".into()))?;
    let guard = lock_enrollment(store).map_err(RestoreFailure::Unconfirmed)?;
    let mut account_saved = false;
    recover_pending_enrollment_locked_with_progress(
        &guard,
        store,
        data_root,
        None,
        &mut account_saved,
    )
    .map_err(|error| {
        if account_saved {
            RestoreFailure::AccountSaved(error)
        } else {
            RestoreFailure::Unconfirmed(error)
        }
    })?;
    let identity = store.import_seed(seed).map_err(|error| {
        if account_saved {
            RestoreFailure::AccountSaved(error.to_string())
        } else {
            RestoreFailure::Unconfirmed(error.to_string())
        }
    })?;
    // AccountStore has already published the identity. Keep a read/recovery path
    // available when device setup fails; repeating import cannot overwrite it.
    ensure_account_device(data_root, &identity).map_err(RestoreFailure::AccountSaved)?;
    Ok(identity.keypair())
}

pub fn public_key_hex(keypair: &KeyPair) -> String {
    hex::encode(keypair.public_key)
}

#[cfg(feature = "local-account")]
pub fn export_seed_hex() -> Result<String, String> {
    let keypair = store().load().map_err(|error| error.to_string())?.keypair();
    Ok(hex::encode(&keypair.secret_key[..32]))
}

/// Removes only this device's persisted account credential. Provider data is
/// retained so signing back in with the same account restores local state.
#[cfg(feature = "local-account")]
pub fn logout() -> Result<(), String> {
    let store = store();
    let guard = lock_enrollment(&store)?;
    recover_pending_enrollment_locked(&guard, &store, &default_data_root(), None)?;
    store
        .delete()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

const MAX_DEVICE_SEED_FILE_BYTES: u64 = 256;

fn device_seed_path(base: &Path) -> PathBuf {
    base.join("device-seed")
}

#[cfg(unix)]
fn missing_directory_chain(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    missing
}

#[cfg(unix)]
fn sync_created_directory_entries(missing: &[PathBuf]) -> Result<(), String> {
    for directory in missing.iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(parent)
            .and_then(|parent| parent.sync_all())
            .map_err(|error| format!("sync device data parent directory: {error}"))?;
    }
    Ok(())
}

pub fn store_device_identity(base: &Path, seed: [u8; 32]) -> Result<(), String> {
    #[cfg(unix)]
    let missing_directories = missing_directory_chain(base);
    std::fs::create_dir_all(base).map_err(|error| format!("create device data: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing_directories)?;
    let path = device_seed_path(base);
    if path.exists() {
        return Err(format!(
            "device identity already exists: {}",
            path.display()
        ));
    }
    let temporary = base.join(format!(
        ".device-seed-{}-{:032x}.tmp",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut temporary_created = false;
    let write_result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("create device identity: {error}"))?;
        temporary_created = true;
        file.write_all(hex::encode(seed).as_bytes())
            .map_err(|error| format!("write device identity: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync device identity: {error}"))?;
        drop(file);
        // Use the existing Android-compatible atomic no-clobber publication.
        AccountStore::publish_synced_file(&temporary, &path)
            .map_err(|error| format!("commit device identity: {error}"))?;
        // Publication is the commit point. Cleanup/fsync failures after this
        // must not make callers treat a committed identity as absent.
        let _ = std::fs::remove_file(&temporary);
        #[cfg(unix)]
        let _ = std::fs::File::open(base).and_then(|directory| directory.sync_all());
        Ok(())
    })();
    if write_result.is_err() && temporary_created {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

pub fn ensure_device_identity(base: &Path) -> Result<(), String> {
    let path = device_seed_path(base);
    if path.exists() {
        if !path.is_file() {
            return Err(format!(
                "device identity path is not a file: {}",
                path.display()
            ));
        }
        load_device_identity(base)?;
        return Ok(());
    }
    let seed: [u8; 32] = rand::random();
    match store_device_identity(base, seed) {
        Ok(()) => Ok(()),
        Err(_error) if path.exists() => {
            load_device_identity(base)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub fn load_device_identity(base: &Path) -> Result<KeyPair, String> {
    let path = device_seed_path(base);
    let file = std::fs::File::open(&path)
        .map_err(|error| format!("failed to read device identity {}: {error}", path.display()))?;
    if file
        .metadata()
        .map_err(|error| {
            format!(
                "failed to inspect device identity {}: {error}",
                path.display()
            )
        })?
        .len()
        > MAX_DEVICE_SEED_FILE_BYTES
    {
        return Err(format!(
            "invalid device identity {}: file is too large",
            path.display()
        ));
    }
    let mut value = String::new();
    file.take(MAX_DEVICE_SEED_FILE_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(|error| format!("failed to read device identity {}: {error}", path.display()))?;
    if value.len() as u64 > MAX_DEVICE_SEED_FILE_BYTES {
        return Err(format!(
            "invalid device identity {}: file is too large",
            path.display()
        ));
    }
    let bytes = hex::decode(value.trim())
        .map_err(|error| format!("invalid device identity {}: {error}", path.display()))?;
    let seed: [u8; 32] = bytes.try_into().map_err(|_| {
        format!(
            "invalid device identity {}: seed must be exactly 32 bytes",
            path.display()
        )
    })?;
    Ok(KeyPair::from_seed(seed))
}

/// Identity and registry data returned by an already-approved device pairing.
/// This type deliberately does not implement Debug: its seeds must not enter logs.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedEnrollment {
    pub account_seed: [u8; 32],
    pub device_seed: [u8; 32],
    pub expected_previous_device_seed: Option<[u8; 32]>,
    pub device_name: String,
    pub platform: String,
    pub devices: Vec<centeral_sdk::protocol::DeviceRecord>,
}

const MAX_ENROLLMENT_RECORD_BYTES: u64 = 1024 * 1024;

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingEnrollment {
    version: u8,
    account_path: PathBuf,
    data_root: PathBuf,
    device_root: Option<PathBuf>,
    account_public_key: String,
    device_public_key: String,
    approved: ApprovedEnrollment,
}

fn normalized_enrollment_path(path: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(path)
        .map_err(|error| format!("resolve enrollment location: {error}"))?;
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("enrollment location must not contain parent components".into());
    }
    Ok(path)
}

fn enrollment_record_path(store: &AccountStore) -> PathBuf {
    store.path().with_extension("pairing-pending.json")
}

/// Serializes supported account/enrollment mutations across application processes.
/// Keep this guard for the entire synchronous recovery and intended mutation.
/// The fixed lock file is never removed or replaced; process exit releases the lock.
/// Arbitrary external edits which do not take this lock are outside this contract.
pub struct EnrollmentGuard {
    _file: std::fs::File,
    account_path: PathBuf,
}

pub fn lock_enrollment(store: &AccountStore) -> Result<EnrollmentGuard, String> {
    let account_path = normalized_enrollment_path(store.path())?;
    let path = account_path.with_extension("pairing-lock");
    let parent = path.parent().ok_or("account location has no parent")?;
    #[cfg(unix)]
    let missing = missing_directory_chain(parent);
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create account coordination directory: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !enrollment_regular_file(&path)? {
                return Err("account coordination file disappeared; retry".into());
            }
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|error| format!("open account coordination file: {error}"))?
        }
        Err(error) => return Err(format!("create account coordination file: {error}")),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Err("account coordination file is not an empty regular file".into());
    }
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            "another account operation is in progress; retry after it finishes".to_string()
        }
        std::fs::TryLockError::Error(error) => format!("lock account operation: {error}"),
    })?;
    Ok(EnrollmentGuard {
        _file: file,
        account_path,
    })
}

fn check_enrollment_guard(guard: &EnrollmentGuard, store: &AccountStore) -> Result<(), String> {
    if guard.account_path != normalized_enrollment_path(store.path())? {
        return Err("account operation guard belongs to a different account location".into());
    }
    Ok(())
}

fn enrollment_record(
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    approved: ApprovedEnrollment,
) -> Result<PendingEnrollment, String> {
    let record = PendingEnrollment {
        version: 1,
        account_path: normalized_enrollment_path(store.path())?,
        data_root: normalized_enrollment_path(data_root)?,
        device_root: device_root.map(normalized_enrollment_path).transpose()?,
        account_public_key: hex::encode(KeyPair::from_seed(approved.account_seed).public_key),
        device_public_key: hex::encode(KeyPair::from_seed(approved.device_seed).public_key),
        approved,
    };
    validate_enrollment_record(&record, store, data_root, device_root)?;
    Ok(record)
}

fn validate_enrollment_record(
    record: &PendingEnrollment,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
) -> Result<(), String> {
    if record.version != 1
        || record.account_path != normalized_enrollment_path(store.path())?
        || record.data_root != normalized_enrollment_path(data_root)?
        || record.device_root != device_root.map(normalized_enrollment_path).transpose()?
        || record.account_public_key
            != hex::encode(KeyPair::from_seed(record.approved.account_seed).public_key)
        || record.device_public_key
            != hex::encode(KeyPair::from_seed(record.approved.device_seed).public_key)
    {
        return Err("pending enrollment version, location, or approved identity differs".into());
    }
    // An explicit device root is a caller-provisioned sandbox anchor (Android
    // Context.filesDir). Never require access to its OS-owned ancestors.
    if let Some(anchor) = record.device_root.as_deref()
        && (!record
            .account_path
            .parent()
            .is_some_and(|parent| parent.starts_with(anchor))
            || !record.data_root.starts_with(anchor))
    {
        return Err("pending enrollment paths escape the provisioned device root".into());
    }
    crate::service::validate_paired_enrollment(
        &record.device_public_key,
        &record.approved.device_name,
        &record.approved.platform,
        &record.approved.devices,
    )
}

fn enrollment_registry(record: &PendingEnrollment) -> PathBuf {
    record
        .data_root
        .join("accounts")
        .join(&record.account_public_key)
}

fn enrollment_device_root(record: &PendingEnrollment) -> PathBuf {
    record
        .device_root
        .clone()
        .unwrap_or_else(|| enrollment_registry(record))
}

fn enrollment_regular_file(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err("enrollment identity or record is not a regular file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("inspect enrollment file: {error}")),
    }
}

fn read_enrollment_unvalidated(store: &AccountStore) -> Result<Option<(PendingEnrollment, Vec<u8>)>, String> {
    let path = enrollment_record_path(store);
    if !enrollment_regular_file(&path)? {
        return Ok(None);
    }
    let file =
        std::fs::File::open(&path).map_err(|error| format!("open pending enrollment: {error}"))?;
    if file.metadata().map_err(|error| error.to_string())?.len() > MAX_ENROLLMENT_RECORD_BYTES {
        return Err("pending enrollment exceeds the private record limit".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENROLLMENT_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read pending enrollment: {error}"))?;
    if bytes.len() as u64 > MAX_ENROLLMENT_RECORD_BYTES {
        return Err("pending enrollment exceeds the private record limit".into());
    }
    // Do not include parser diagnostics that could echo a secret field value.
    let record: PendingEnrollment = serde_json::from_slice(&bytes)
        .map_err(|_| "pending enrollment is malformed; original record retained".to_string())?;
    Ok(Some((record, bytes)))
}

fn read_enrollment(store: &AccountStore, data_root: &Path, device_root: Option<&Path>) -> Result<Option<(PendingEnrollment, Vec<u8>)>, String> {
    let Some((record, bytes)) = read_enrollment_unvalidated(store)? else {return Ok(None)};
    validate_enrollment_record(&record, store, data_root, device_root)?;
    Ok(Some((record, bytes)))
}

/// Recover only the exact old CLI or current Android journal under the same
/// account lock. A malformed record is not a fallback or a new enrollment.
pub fn recover_android_layout_enrollment_locked(
    guard: &EnrollmentGuard, store: &AccountStore, data_root: &Path,
    files_dir: &Path, legacy_layout: bool,
) -> Result<Option<centeral_core::Identity>, String> {
    check_enrollment_guard(guard, store)?;
    let Some((record, _)) = read_enrollment_unvalidated(store)? else {return Ok(None)};
    let root = match record.device_root.as_deref() {
        None if legacy_layout => None,
        Some(actual) if actual == normalized_enrollment_path(files_dir)? => Some(files_dir),
        _ => return Err("pending enrollment belongs to another device layout".into()),
    };
    validate_enrollment_record(&record, store, data_root, root)?;
    // The exact record is still durable. Check the original account before
    // publishing any credential/seed/registry; bind the imported registry
    // before retiring the approved intent, including cold retry.
    crate::service::preflight_android_enrollment_registry(&enrollment_registry(&record), &record.approved.account_seed)?;
    recover_pending_enrollment_locked_with_barriers_and_progress(
        guard, store, data_root, root,
        |path| sync_enrollment_parent(path,root),
        |record| {
            import_enrollment_registry(record)?;
            crate::service::seal_android_enrollment_registry(&enrollment_registry(record), &record.approved.account_seed, &record.device_public_key)
        }, &mut false,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnrollmentDeviceState {
    Missing,
    Previous,
    Approved,
}

fn preflight_enrollment(
    record: &PendingEnrollment,
    store: &AccountStore,
) -> Result<(bool, EnrollmentDeviceState), String> {
    // Inspect both destinations before publishing either missing identity.
    let account_present = enrollment_regular_file(store.path())?;
    if account_present {
        let identity = store
            .load()
            .map_err(|_| "existing account credential cannot be read".to_string())?;
        if identity.keypair().secret_key[..32] != record.approved.account_seed {
            return Err(
                "existing account identity differs; enrollment and credentials retained".into(),
            );
        }
    }
    let root = enrollment_device_root(record);
    let device = if enrollment_regular_file(&device_seed_path(&root))? {
        let current = load_device_identity(&root)?;
        if current.secret_key[..32] == record.approved.device_seed {
            EnrollmentDeviceState::Approved
        } else if record
            .approved
            .expected_previous_device_seed
            .is_some_and(|seed| current.secret_key[..32] == seed)
        {
            EnrollmentDeviceState::Previous
        } else {
            return Err(
                "existing device identity differs; enrollment and credentials retained".into(),
            );
        }
    } else {
        if record.approved.expected_previous_device_seed.is_some() {
            return Err("recorded prior device identity is missing; enrollment retained".into());
        }
        EnrollmentDeviceState::Missing
    };
    Ok((account_present, device))
}

fn publish_enrollment_file(
    path: &Path,
    bytes: &[u8],
    expected_previous_seed: Option<[u8; 32]>,
) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    let missing = missing_directory_chain(parent);
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create enrollment directory: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing)?;
    let temporary = parent.join(format!(
        ".enrollment-{}-{:032x}.tmp",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("create enrollment staging file: {error}"))?;
    let result = (|| -> Result<(), String> {
        file.write_all(bytes)
            .map_err(|error| format!("write enrollment staging file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync enrollment staging file: {error}"))?;
        drop(file);
        if let Some(previous) = expected_previous_seed {
            if !enrollment_regular_file(path)?
                || load_device_identity(parent)?.secret_key[..32] != previous
            {
                return Err(
                    "prior device identity changed before commit; enrollment retained".into(),
                );
            }
            // The approved journal retains the exact preimage until registry import succeeds.
            std::fs::rename(&temporary, path)
                .map_err(|error| format!("commit approved device identity: {error}"))?;
        } else {
            AccountStore::publish_synced_file(&temporary, path)
                .map_err(|error| format!("publish enrollment file without replacement: {error}"))?;
        }
        let _ = std::fs::remove_file(&temporary);
        // Match the existing supported platform contract; no Windows directory fsync.
        #[cfg(unix)]
        let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Finish an already-approved, fixed-path enrollment without contacting a peer.
/// None means no journal exists. Some is returned only after identity and registry
/// completion and retirement of that exact journal. Malformed/conflicting data is retained.
pub fn recover_pending_enrollment(
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
) -> Result<Option<centeral_core::Identity>, String> {
    let guard = lock_enrollment(store)?;
    recover_pending_enrollment_locked(&guard, store, data_root, device_root)
}

/// Replay while the caller retains the same guard through its following mutation.
pub fn recover_pending_enrollment_locked(
    guard: &EnrollmentGuard,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
) -> Result<Option<centeral_core::Identity>, String> {
    recover_pending_enrollment_locked_with_progress(
        guard,
        store,
        data_root,
        device_root,
        &mut false,
    )
}

fn recover_pending_enrollment_locked_with_progress(
    guard: &EnrollmentGuard,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    account_saved: &mut bool,
) -> Result<Option<centeral_core::Identity>, String> {
    recover_pending_enrollment_locked_with_barriers_and_progress(
        guard,
        store,
        data_root,
        device_root,
        |path| sync_enrollment_parent(path, device_root),
        import_enrollment_registry,
        account_saved,
    )
}

// Repeat the same directory-entry barriers on every recovery, including
// directories left visible by an earlier failed creation barrier. Some(anchor)
// is provisioned by the caller; existence alone does not establish durability.
fn sync_enrollment_parent_with_directory_sync(
    path: &Path,
    anchor: Option<&Path>,
    mut sync_directory: impl FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let path = normalized_enrollment_path(path)?;
    let anchor = anchor.map(normalized_enrollment_path).transpose()?;
    let parent = path
        .parent()
        .ok_or("enrollment path has no parent directory")?;
    if anchor
        .as_deref()
        .is_some_and(|anchor| !parent.starts_with(anchor))
    {
        return Err("enrollment barrier path escapes the provisioned device root".into());
    }
    for directory in parent.ancestors() {
        sync_directory(directory)?;
        if anchor.as_deref() == Some(directory) {
            break;
        }
    }
    Ok(())
}

fn sync_enrollment_parent(path: &Path, anchor: Option<&Path>) -> Result<(), String> {
    // Standalone Android helpers keep the normal per-account device path.
    // Their launcher provisions HOME, but Android owns the ancestors above it.
    #[cfg(all(target_os = "android", feature = "desktop-provider-owner"))]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(all(target_os = "android", feature = "desktop-provider-owner"))]
    let anchor = anchor.or_else(|| home.as_deref().filter(|dir| dir.is_absolute()));
    sync_enrollment_parent_with_directory_sync(path, anchor, |directory| {
        #[cfg(not(unix))]
        let _ = directory;
        #[cfg(unix)]
        std::fs::File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("sync enrollment parent directory: {error}"))?;
        Ok(())
    })
}

fn import_enrollment_registry(record: &PendingEnrollment) -> Result<(), String> {
    crate::service::import_paired_devices_with_directory_sync(
        &enrollment_registry(record),
        &record.approved.account_seed,
        record.device_public_key.clone(),
        record.approved.device_name.clone(),
        record.approved.platform.clone(),
        record.approved.devices.clone(),
        |base_path| {
            crate::service::sync_service_state_directory(base_path)?;
            // The service directory's entry and every created ancestor also
            // need a retry barrier. Preserve the explicit Android anchor here.
            sync_enrollment_parent(&base_path.join("service"), record.device_root.as_deref())
        },
    )
}

#[cfg(test)]
fn recover_pending_enrollment_locked_with_barriers(
    guard: &EnrollmentGuard,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    sync_parent: impl FnMut(&Path) -> Result<(), String>,
    import_registry: impl FnOnce(&PendingEnrollment) -> Result<(), String>,
) -> Result<Option<centeral_core::Identity>, String> {
    recover_pending_enrollment_locked_with_barriers_and_progress(
        guard,
        store,
        data_root,
        device_root,
        sync_parent,
        import_registry,
        &mut false,
    )
}

fn recover_pending_enrollment_locked_with_barriers_and_progress(
    guard: &EnrollmentGuard,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    mut sync_parent: impl FnMut(&Path) -> Result<(), String>,
    import_registry: impl FnOnce(&PendingEnrollment) -> Result<(), String>,
    account_saved: &mut bool,
) -> Result<Option<centeral_core::Identity>, String> {
    check_enrollment_guard(guard, store)?;
    let Some((record, original_bytes)) = read_enrollment(store, data_root, device_root)? else {
        return Ok(None);
    };
    // A visible journal is not sufficient after a failed publication barrier.
    // Make the approved intent durable before any credential can change.
    sync_parent(&enrollment_record_path(store))?;
    let (account_present, device_state) = preflight_enrollment(&record, store)?;
    *account_saved |= account_present;
    let root = enrollment_device_root(&record);
    match device_state {
        EnrollmentDeviceState::Missing => {
            publish_enrollment_file(
                &device_seed_path(&root),
                hex::encode(record.approved.device_seed).as_bytes(),
                None,
            )?;
        }
        EnrollmentDeviceState::Previous => {
            publish_enrollment_file(
                &device_seed_path(&root),
                hex::encode(record.approved.device_seed).as_bytes(),
                record.approved.expected_previous_device_seed,
            )?;
        }
        EnrollmentDeviceState::Approved => {}
    }
    if !account_present {
        store
            .import_seed(record.approved.account_seed)
            .map_err(|error| format!("publish approved account credential: {error}"))?;
        *account_saved = true;
    }
    // A disk/registry error leaves the full approved payload for a local retry.
    import_registry(&record)?;
    let identity = store
        .load()
        .map_err(|_| "completed enrollment account cannot be read".to_string())?;
    let (_, device_state) = preflight_enrollment(&record, store)?;
    if device_state != EnrollmentDeviceState::Approved {
        return Err(
            "approved device identity changed after registry import; enrollment retained".into(),
        );
    }
    // Recheck both publication barriers even when replay found the approved
    // credentials already present. The device root may be separate on Android.
    sync_parent(store.path())?;
    sync_parent(&device_seed_path(&root))?;
    let Some((_, current_bytes)) = read_enrollment(store, data_root, device_root)? else {
        return Err("pending enrollment disappeared before retirement".into());
    };
    if current_bytes != original_bytes {
        return Err("pending enrollment changed before retirement; record retained".into());
    }
    let path = enrollment_record_path(store);
    std::fs::remove_file(&path).map_err(|error| format!("retire completed enrollment: {error}"))?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
    }
    Ok(Some(identity))
}

/// Call only with the original payload returned by an approved PendingDevicePairing.
/// The journal is authoritative recovery intent before any credential transition.
/// Existing unbound Android transport replacement requires its exact captured prior seed.
pub fn save_approved_enrollment(
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    approved: ApprovedEnrollment,
) -> Result<centeral_core::Identity, String> {
    let guard = lock_enrollment(store)?;
    save_approved_enrollment_locked(&guard, store, data_root, device_root, approved)
}

/// Save while retaining the caller's account guard; never reacquires that lock.
pub fn save_approved_enrollment_locked(
    guard: &EnrollmentGuard,
    store: &AccountStore,
    data_root: &Path,
    device_root: Option<&Path>,
    approved: ApprovedEnrollment,
) -> Result<centeral_core::Identity, String> {
    check_enrollment_guard(guard, store)?;
    let record = enrollment_record(store, data_root, device_root, approved)?;
    match read_enrollment(store, data_root, device_root)? {
        Some((existing, _)) if existing == record => {}
        Some(_) => {
            return Err("another approved enrollment is pending; original record retained".into());
        }
        None => {
            let (account_present, _) = preflight_enrollment(&record, store)?;
            if account_present {
                return Err("account already exists; no new enrollment was published".into());
            }
            let bytes = serde_json::to_vec(&record)
                .map_err(|_| "encode approved enrollment".to_string())?;
            if bytes.len() as u64 > MAX_ENROLLMENT_RECORD_BYTES {
                return Err("approved enrollment exceeds the private record limit".into());
            }
            publish_enrollment_file(&enrollment_record_path(store), &bytes, None)?;
        }
    }
    recover_pending_enrollment_locked(guard, store, data_root, device_root)?
        .ok_or_else(|| "approved enrollment disappeared before recovery".to_string())
}

#[cfg(test)]
mod enrollment_tests {
    use super::*;

    #[cfg(feature = "local-account")]
    #[test]
    fn restore_device_failure_can_reopen_the_published_account() {
        let temp = tempfile::tempdir().unwrap();
        let store = AccountStore::new(temp.path().join("config/account.json"));
        let data = temp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let obstruction = data.join("accounts");
        std::fs::write(&obstruction, b"owned restore fixture").unwrap();
        let seed = [83; 32];
        let input = hex::encode(seed);
        let expected = centeral_core::Identity::from_seed(seed).public_key_hex();
        let failure = match restore_from_seed_hex_in(&store, &data, &input) {
            Ok(_) => panic!("device obstruction must fail Restore"),
            Err(failure) => failure,
        };
        assert!(matches!(failure, RestoreFailure::AccountSaved(_)));
        assert_eq!(store.load().unwrap().public_key_hex(), expected);
        let account_bytes = std::fs::read(store.path()).unwrap();
        assert!(std::fs::read(&obstruction).unwrap() == b"owned restore fixture");

        std::fs::remove_file(obstruction).unwrap();
        let repeated = match restore_from_seed_hex_in(&store, &data, &input) {
            Ok(_) => panic!("repeating Restore must not overwrite the saved account"),
            Err(failure) => failure,
        };
        assert_eq!(
            repeated.into_parts().0,
            centeral_core::Error::AccountExists(store.path().to_path_buf()).to_string()
        );
        assert!(std::fs::read(store.path()).unwrap() == account_bytes);

        let reopened = load_keypair_in(&store, &data)
            .unwrap()
            .expect("saved account");
        assert_eq!(public_key_hex(&reopened), expected);
        let root = data.join("accounts").join(&expected);
        let device = load_device_identity(&root).unwrap().public_key;
        let second = load_keypair_in(&store, &data)
            .unwrap()
            .expect("saved account");
        assert_eq!(public_key_hex(&second), expected);
        assert_eq!(load_device_identity(&root).unwrap().public_key, device);
        assert!(std::fs::read(store.path()).unwrap() == account_bytes);
    }

    #[cfg(feature = "local-account")]
    #[test]
    fn restore_prepublication_failures_do_not_confirm_an_account() {
        let temp = tempfile::tempdir().unwrap();
        let store = AccountStore::new(temp.path().join("config/account.json"));
        let data = temp.path().join("data");
        for input in ["", "not a seed", "abcd"] {
            let failure = match restore_from_seed_hex_in(&store, &data, input) {
                Ok(_) => panic!("invalid input must fail Restore"),
                Err(failure) => failure,
            };
            assert!(!failure.into_parts().1);
            assert!(!store.path().exists());
            assert!(!temp.path().join("config").exists());
            assert!(!data.exists());
        }
        let obstruction = temp.path().join("config");
        std::fs::write(&obstruction, b"owned config obstruction").unwrap();
        let failure = match restore_from_seed_hex_in(&store, &data, &hex::encode([84; 32])) {
            Ok(_) => panic!("account path obstruction must fail Restore"),
            Err(failure) => failure,
        };
        assert!(!failure.into_parts().1);
        assert!(!store.path().exists());
        assert!(std::fs::read(&obstruction).unwrap() == b"owned config obstruction");
        assert!(!data.exists());
    }

    #[cfg(feature = "local-account")]
    #[test]
    fn restore_after_completed_enrollment_retains_its_account_open_retry() {
        let temp = tempfile::tempdir().unwrap();
        let (store, data, record) = staged(temp.path(), approved());
        let failure = match restore_from_seed_hex_in(&store, &data, &hex::encode([85; 32])) {
            Ok(_) => panic!("Restore must not replace the recovered enrollment"),
            Err(failure) => failure,
        };
        assert!(matches!(failure, RestoreFailure::AccountSaved(_)));
        assert_eq!(
            store.load().unwrap().public_key_hex(),
            record.account_public_key
        );
        assert!(!enrollment_record_path(&store).exists());
        let reopened = load_keypair_in(&store, &data)
            .unwrap()
            .expect("recovered account");
        assert_eq!(public_key_hex(&reopened), record.account_public_key);
    }

    #[cfg(feature = "local-account")]
    #[test]
    fn restore_pending_registry_failure_retains_confirmed_account_recovery() {
        for account_present in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (store, data, record) = staged(temp.path(), approved());
            if account_present {
                store.import_seed(record.approved.account_seed).unwrap();
            }
            let root = enrollment_registry(&record);
            std::fs::create_dir_all(&root).unwrap();
            let obstruction = root.join("service");
            std::fs::write(&obstruction, b"owned pending restore fixture").unwrap();
            let journal = std::fs::read(enrollment_record_path(&store)).unwrap();

            let failure = match restore_from_seed_hex_in(&store, &data, &hex::encode([86; 32])) {
                Ok(_) => panic!("pending registry obstruction must fail Restore"),
                Err(failure) => failure,
            };
            assert!(matches!(failure, RestoreFailure::AccountSaved(_)));
            assert_eq!(
                store.load().unwrap().public_key_hex(),
                record.account_public_key
            );
            let account_bytes = std::fs::read(store.path()).unwrap();
            let device = load_device_identity(&root).unwrap().public_key;
            assert_eq!(
                device,
                KeyPair::from_seed(record.approved.device_seed).public_key
            );
            assert!(std::fs::read(enrollment_record_path(&store)).unwrap() == journal);
            assert!(std::fs::read(&obstruction).unwrap() == b"owned pending restore fixture");

            std::fs::remove_file(obstruction).unwrap();
            let reopened = load_keypair_in(&store, &data)
                .unwrap()
                .expect("approved account");
            assert_eq!(public_key_hex(&reopened), record.account_public_key);
            assert!(std::fs::read(store.path()).unwrap() == account_bytes);
            assert_eq!(load_device_identity(&root).unwrap().public_key, device);
            assert!(!enrollment_record_path(&store).exists());
            let snapshot =
                crate::service::load_ui_snapshot_with_seed(&root, &record.approved.account_seed)
                    .unwrap();
            assert!(
                snapshot
                    .devices
                    .iter()
                    .any(|device| device.id == record.approved.devices[0].id)
            );
        }
    }

    fn approved() -> ApprovedEnrollment {
        ApprovedEnrollment {
            account_seed: [31; 32],
            device_seed: [47; 32],
            expected_previous_device_seed: None,
            device_name: "Approved laptop".into(),
            platform: "fixture".into(),
            devices: vec![centeral_sdk::protocol::DeviceRecord {
                id: hex::encode(KeyPair::from_seed([61; 32]).public_key),
                name: "Approved remote".into(),
                platform: "remote-fixture".into(),
                added_at: 11,
                last_seen_at: 19,
                current: false,
                revoked: false,
            }],
        }
    }

    fn staged(
        temp: &Path,
        value: ApprovedEnrollment,
    ) -> (AccountStore, PathBuf, PendingEnrollment) {
        let store = AccountStore::new(temp.join("config/account.json"));
        let data = temp.join("data");
        let record = enrollment_record(&store, &data, None, value).unwrap();
        publish_enrollment_file(
            &enrollment_record_path(&store),
            &serde_json::to_vec(&record).unwrap(),
            None,
        )
        .unwrap();
        (store, data, record)
    }

    fn bytes(path: &Path) -> Option<Vec<u8>> {
        match std::fs::read(path) {
            Ok(value) => Some(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("fixture read failed: {error}"),
        }
    }

    #[test]
    fn android_layout_recovery_seals_exact_cli_and_current_journals_before_retirement() {
        for legacy in [true,false] {
            let temp=tempfile::tempdir().unwrap();
            let files=temp.path().join("files");
            std::fs::create_dir_all(&files).unwrap();
            let store=AccountStore::new(if legacy {files.join("config/centeral/account.json")} else {files.join("account.json")});
            let data=if legacy {files.join("data/centeral")} else {files.join("data")};
            let root=if legacy {None} else {Some(files.as_path())};
            let record=enrollment_record(&store,&data,root,approved()).unwrap();
            let journal=serde_json::to_vec(&record).unwrap();
            publish_enrollment_file(&enrollment_record_path(&store),&journal,None).unwrap();
            let lock=lock_enrollment(&store).unwrap();
            if legacy {
                assert!(recover_android_layout_enrollment_locked(&lock,&store,&data,&files,false).is_err());
                assert_eq!(std::fs::read(enrollment_record_path(&store)).unwrap(),journal);
                assert!(!store.exists());
            }
            let identity=recover_android_layout_enrollment_locked(&lock,&store,&data,&files,legacy).unwrap().unwrap();
            assert_eq!(identity.public_key_hex(),record.account_public_key);
            let base=enrollment_registry(&record);
            assert_eq!(crate::service::authenticated_mobile_migration_device(&base,&record.approved.account_seed).unwrap(),record.device_public_key);
            assert_eq!(load_device_identity(&enrollment_device_root(&record)).unwrap().public_key, KeyPair::from_seed(record.approved.device_seed).public_key);
            assert!(!enrollment_record_path(&store).exists());
            let registry=base.join("service/registry.json");
            let before=std::fs::read(&registry).unwrap();
            assert!(recover_android_layout_enrollment_locked(&lock,&store,&data,&files,legacy).unwrap().is_none());
            assert_eq!(std::fs::read(&registry).unwrap(),before);
        }
    }

    #[test]
    fn approved_enrollment_recovers_each_identity_prefix_and_registry() {
        for prefix in 0..5 {
            let temp = tempfile::tempdir().unwrap();
            let (store, data, record) = if prefix == 4 {
                let store = AccountStore::new(temp.path().join("config/account.json"));
                let data = temp.path().join("data");
                let record = enrollment_record(&store, &data, None, approved()).unwrap();
                (store, data, record)
            } else {
                staged(temp.path(), approved())
            };
            let root = enrollment_device_root(&record);
            if prefix & 1 != 0 {
                store_device_identity(&root, record.approved.device_seed).unwrap();
            }
            if prefix & 2 != 0 {
                store.import_seed(record.approved.account_seed).unwrap();
            }
            let old_account = bytes(store.path());
            let old_device = bytes(&device_seed_path(&root));
            let identity = if prefix == 4 {
                save_approved_enrollment(&store, &data, None, record.approved.clone()).unwrap()
            } else {
                recover_pending_enrollment(&store, &data, None)
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(identity.public_key_hex(), record.account_public_key);
            assert_eq!(store.load().unwrap().public_key(), identity.public_key());
            assert_eq!(
                load_device_identity(&root).unwrap().secret_key[..32],
                record.approved.device_seed
            );
            if let Some(old) = old_account {
                assert_eq!(bytes(store.path()).unwrap(), old);
            }
            if let Some(old) = old_device {
                assert_eq!(bytes(&device_seed_path(&root)).unwrap(), old);
            }
            let snapshot = crate::service::load_ui_snapshot_with_seed(
                &enrollment_registry(&record),
                &record.approved.account_seed,
            )
            .unwrap();
            assert!(
                snapshot
                    .devices
                    .iter()
                    .any(|device| device.id == record.device_public_key
                        && device.current
                        && device.name == "Approved laptop")
            );
            assert_eq!(snapshot.devices.len(), 2);
            assert_eq!(
                snapshot
                    .devices
                    .iter()
                    .find(|device| device.id == record.approved.devices[0].id),
                Some(&record.approved.devices[0])
            );
            assert!(!enrollment_record_path(&store).exists());
            // Model interruption after registry commit but before journal retirement.
            let registry = enrollment_registry(&record).join("service/registry.json");
            let committed = bytes(&registry).unwrap();
            publish_enrollment_file(
                &enrollment_record_path(&store),
                &serde_json::to_vec(&record).unwrap(),
                None,
            )
            .unwrap();
            assert!(
                recover_pending_enrollment(&store, &data, None)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(bytes(&registry).unwrap(), committed);
            assert!(
                recover_pending_enrollment(&store, &data, None)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn approved_enrollment_preflights_all_identities_before_writes() {
        for conflict in 0..4 {
            let temp = tempfile::tempdir().unwrap();
            let (store, data, record) = staged(temp.path(), approved());
            let root = enrollment_device_root(&record);
            match conflict {
                0 => {
                    store.import_seed([99; 32]).unwrap();
                }
                1 => {
                    store_device_identity(&root, [99; 32]).unwrap();
                }
                2 => {
                    store.import_seed(record.approved.account_seed).unwrap();
                    store_device_identity(&root, [99; 32]).unwrap();
                }
                _ => {}
            }
            let paths = [
                store.path().to_path_buf(),
                device_seed_path(&root),
                enrollment_record_path(&store),
            ];
            let before: Vec<_> = paths.iter().map(|path| bytes(path)).collect();
            let wrong = temp.path().join("wrong-data");
            let expected = if conflict == 3 {
                wrong.as_path()
            } else {
                data.as_path()
            };
            assert!(recover_pending_enrollment(&store, expected, None).is_err());
            assert_eq!(
                paths.iter().map(|path| bytes(path)).collect::<Vec<_>>(),
                before
            );
            assert!(
                !enrollment_registry(&record)
                    .join("service/registry.json")
                    .exists()
            );
            assert!(!wrong.exists());
        }
        let temp = tempfile::tempdir().unwrap();
        let (store, data, record) = staged(temp.path(), approved());
        let root = enrollment_device_root(&record);
        store.import_seed(record.approved.account_seed).unwrap();
        store_device_identity(&root, record.approved.device_seed).unwrap();
        let paths = [
            store.path().to_path_buf(),
            device_seed_path(&root),
            enrollment_record_path(&store),
        ];
        let original: Vec<_> = paths.iter().map(|path| bytes(path)).collect();
        let mut different = record.approved.clone();
        different.device_name = "Another approval".into();
        assert!(save_approved_enrollment(&store, &data, None, different).is_err());
        assert_eq!(
            paths.iter().map(|path| bytes(path)).collect::<Vec<_>>(),
            original
        );
        // The public call opens a distinct file descriptor and must fail while held.
        let guard = lock_enrollment(&store).unwrap();
        assert!(recover_pending_enrollment(&store, &data, None).is_err());
        assert!(save_approved_enrollment(&store, &data, None, record.approved.clone()).is_err());
        assert_eq!(
            paths.iter().map(|path| bytes(path)).collect::<Vec<_>>(),
            original
        );
        drop(guard);
        assert!(
            recover_pending_enrollment(&store, &data, None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn malformed_approved_enrollment_preserves_original_record() {
        for case in 0..8 {
            let temp = tempfile::tempdir().unwrap();
            let (store, data, record) = staged(temp.path(), approved());
            let mut value = serde_json::to_value(&record).unwrap();
            match case {
                1 => value["version"] = serde_json::json!(2),
                2 => value["approved"]["account_seed"] = serde_json::json!([1, 2]),
                3 => value["device_public_key"] = serde_json::json!("invalid"),
                4 => {
                    value["approved"]
                        .as_object_mut()
                        .unwrap()
                        .remove("device_seed");
                }
                5 => value["approved"]["device_name"] = serde_json::json!(42),
                6 => value["approved"]["devices"] = serde_json::json!([{}]),
                _ => {}
            }
            let malformed = match case {
                0 => b"{\"approved\":".to_vec(),
                7 => vec![b' '; MAX_ENROLLMENT_RECORD_BYTES as usize + 1],
                _ => serde_json::to_vec(&value).unwrap(),
            };
            std::fs::write(enrollment_record_path(&store), &malformed).unwrap();
            assert!(recover_pending_enrollment(&store, &data, None).is_err());
            assert_eq!(
                std::fs::read(enrollment_record_path(&store)).unwrap(),
                malformed
            );
            assert!(!store.path().exists());
            assert!(!device_seed_path(&enrollment_device_root(&record)).exists());
            assert!(!data.exists());
        }
    }

    #[test]
    fn approved_enrollment_keeps_payload_until_registry_retry_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let (store, data, record) = staged(temp.path(), approved());
        let root = enrollment_registry(&record);
        std::fs::create_dir_all(&root).unwrap();
        let obstruction = root.join("service");
        std::fs::write(&obstruction, b"preserve this fixture").unwrap();
        let original = std::fs::read(enrollment_record_path(&store)).unwrap();
        assert!(recover_pending_enrollment(&store, &data, None).is_err());
        assert_eq!(
            std::fs::read(enrollment_record_path(&store)).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read(&obstruction).unwrap(),
            b"preserve this fixture"
        );
        assert_eq!(
            store.load().unwrap().public_key_hex(),
            record.account_public_key
        );
        assert_eq!(
            load_device_identity(&root).unwrap().secret_key[..32],
            record.approved.device_seed
        );
        std::fs::remove_file(obstruction).unwrap();
        assert!(
            recover_pending_enrollment(&store, &data, None)
                .unwrap()
                .is_some()
        );
        assert!(!enrollment_record_path(&store).exists());
        let snapshot =
            crate::service::load_ui_snapshot_with_seed(&root, &record.approved.account_seed)
                .unwrap();
        assert_eq!(
            snapshot
                .devices
                .iter()
                .find(|device| device.id == record.approved.devices[0].id),
            Some(&record.approved.devices[0])
        );

        // A retained registry can be newer than the original approval payload.
        let retained = tempfile::tempdir().unwrap();
        let (store, data, record) = staged(retained.path(), approved());
        let root = enrollment_registry(&record);
        let mut revoked = record.approved.devices[0].clone();
        revoked.revoked = true;
        revoked.last_seen_at = 41;
        revoked.name = "Newer retained remote".into();
        let mut retained_only = revoked.clone();
        retained_only.id = hex::encode(KeyPair::from_seed([71; 32]).public_key);
        retained_only.name = "Retained only".into();
        crate::service::import_paired_devices(
            &root,
            &record.approved.account_seed,
            record.device_public_key.clone(),
            record.approved.device_name.clone(),
            record.approved.platform.clone(),
            vec![revoked.clone(), retained_only.clone()],
        )
        .unwrap();
        assert!(
            recover_pending_enrollment(&store, &data, None)
                .unwrap()
                .is_some()
        );
        let snapshot =
            crate::service::load_ui_snapshot_with_seed(&root, &record.approved.account_seed)
                .unwrap();
        assert_eq!(snapshot.devices.len(), 3);
        assert_eq!(
            snapshot
                .devices
                .iter()
                .find(|device| device.id == revoked.id),
            Some(&revoked)
        );
        assert_eq!(
            snapshot
                .devices
                .iter()
                .find(|device| device.id == retained_only.id),
            Some(&retained_only)
        );
    }

    #[test]
    fn approved_enrollment_replaces_only_its_recorded_unbound_device() {
        for already_approved in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = AccountStore::new(temp.path().join("account.json"));
            let data = temp.path().join("data");
            let prior = [11; 32];
            let mut value = approved();
            value.expected_previous_device_seed = Some(prior);
            let record = enrollment_record(&store, &data, Some(temp.path()), value).unwrap();
            store_device_identity(
                temp.path(),
                if already_approved {
                    record.approved.device_seed
                } else {
                    prior
                },
            )
            .unwrap();
            publish_enrollment_file(
                &enrollment_record_path(&store),
                &serde_json::to_vec(&record).unwrap(),
                None,
            )
            .unwrap();
            assert!(
                recover_pending_enrollment(&store, &data, Some(temp.path()))
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                load_device_identity(temp.path()).unwrap().secret_key[..32],
                record.approved.device_seed
            );
            assert!(!enrollment_record_path(&store).exists());
        }
    }

    #[test]
    fn approved_enrollment_refuses_third_device_and_cannot_resurrect_after_logout() {
        let temp = tempfile::tempdir().unwrap();
        let store = AccountStore::new(temp.path().join("account.json"));
        let data = temp.path().join("data");
        let mut value = approved();
        value.expected_previous_device_seed = Some([11; 32]);
        store_device_identity(temp.path(), [12; 32]).unwrap();
        let original = std::fs::read(device_seed_path(temp.path())).unwrap();
        assert!(save_approved_enrollment(&store, &data, Some(temp.path()), value).is_err());
        assert_eq!(
            std::fs::read(device_seed_path(temp.path())).unwrap(),
            original
        );
        assert!(!store.path().exists());
        assert!(!enrollment_record_path(&store).exists());

        let other = tempfile::tempdir().unwrap();
        let (store, data, _) = staged(other.path(), approved());
        let identity = recover_pending_enrollment(&store, &data, None)
            .unwrap()
            .unwrap();
        assert!(matches!(
            store.create(),
            Err(centeral_core::Error::AccountExists(_))
        ));
        assert!(matches!(
            store.import_seed([99; 32]),
            Err(centeral_core::Error::AccountExists(_))
        ));
        assert_eq!(store.load().unwrap().public_key(), identity.public_key());
        store.delete().unwrap();
        assert!(
            recover_pending_enrollment(&store, &data, None)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            store.load(),
            Err(centeral_core::Error::AccountMissing(_))
        ));
    }

    #[test]
    fn approved_enrollment_retains_intent_until_directory_barriers_succeed() {
        for android_roots in [false, true] {
            for failing_barrier in [
                "journal",
                "account",
                "device",
                "registry",
                "registry-ancestor",
            ] {
                let temp = tempfile::tempdir().unwrap();
                // The fixture root is provisioned before enrollment, like files_dir.
                let device_root = android_roots.then(|| temp.path().to_path_buf());
                let (store, data, record) = if let Some(files) = device_root.as_deref() {
                    let store = AccountStore::new(files.join("account.json"));
                    let data = files.join("data");
                    let record = enrollment_record(&store, &data, Some(files), approved()).unwrap();
                    publish_enrollment_file(
                        &enrollment_record_path(&store),
                        &serde_json::to_vec(&record).unwrap(),
                        None,
                    )
                    .unwrap();
                    (store, data, record)
                } else {
                    staged(temp.path(), approved())
                };
                let journal = enrollment_record_path(&store);
                let journal_bytes = std::fs::read(&journal).unwrap();
                let device = device_seed_path(&enrollment_device_root(&record));
                let registry_root = enrollment_registry(&record);
                let registry = registry_root.join("service/registry.json");
                let guard = lock_enrollment(&store).unwrap();
                let mut committed_registry: Option<Vec<u8>> = None;
                // Record the fixed obligation before registry directories exist.
                // Collecting paths does not access or create any directory.
                let mut registry_ancestors = Vec::new();
                sync_enrollment_parent_with_directory_sync(
                    &registry_root.join("service"),
                    device_root.as_deref(),
                    |directory| {
                        registry_ancestors.push(directory.to_path_buf());
                        Ok(())
                    },
                )
                .unwrap();
                assert!(registry_ancestors.contains(&data));
                if let Some(anchor) = device_root.as_deref() {
                    assert_eq!(
                        registry_ancestors.last().map(PathBuf::as_path),
                        Some(anchor)
                    );
                    assert!(
                        registry_ancestors
                            .iter()
                            .all(|directory| directory.starts_with(anchor))
                    );
                }
                let failed_ancestor_prefix: Vec<PathBuf> = registry_ancestors
                    .iter()
                    .take_while(|directory| directory.as_path() != data)
                    .cloned()
                    .chain(std::iter::once(data.clone()))
                    .collect();

                // Repeat the modeled error after the first committed publication
                // to cover Approved credentials and the importer's no-op route.
                for _ in 0..2 {
                    let mut parent_barriers = Vec::new();
                    let mut registry_imports = 0;
                    let mut failed_registry_barriers = 0;
                    let error = recover_pending_enrollment_locked_with_barriers(
                        &guard,
                        &store,
                        &data,
                        device_root.as_deref(),
                        |path| {
                            parent_barriers.push(path.to_path_buf());
                            let fails = match failing_barrier {
                                "journal" => path == journal,
                                "account" => path == store.path(),
                                "device" => path == device,
                                _ => false,
                            };
                            if fails {
                                Err(format!("modeled {failing_barrier} directory barrier"))
                            } else {
                                sync_enrollment_parent(path, device_root.as_deref())
                            }
                        },
                        |pending| {
                            registry_imports += 1;
                            if matches!(failing_barrier, "registry" | "registry-ancestor") {
                                crate::service::import_paired_devices_with_directory_sync(
                                    &enrollment_registry(pending),
                                    &pending.approved.account_seed,
                                    pending.device_public_key.clone(),
                                    pending.approved.device_name.clone(),
                                    pending.approved.platform.clone(),
                                    pending.approved.devices.clone(),
                                    |path| {
                                        assert_eq!(path, registry_root);
                                        failed_registry_barriers += 1;
                                        if failing_barrier == "registry" {
                                            return Err("modeled registry directory barrier".into());
                                        }
                                        crate::service::sync_service_state_directory(path)?;
                                        let mut visited = Vec::new();
                                        let result = sync_enrollment_parent_with_directory_sync(
                                            &path.join("service"),
                                            pending.device_root.as_deref(),
                                            |directory| {
                                                visited.push(directory.to_path_buf());
                                                if directory == data {
                                                    Err("modeled registry-ancestor directory barrier".into())
                                                } else {
                                                    Ok(())
                                                }
                                            },
                                        );
                                        // The same previously failed ancestor is revisited
                                        // after all directories and registry already exist.
                                        assert_eq!(visited, failed_ancestor_prefix);
                                        result
                                    },
                                )
                            } else {
                                import_enrollment_registry(pending)
                            }
                        },
                    )
                    .err()
                    .expect("the modeled barrier must prevent intent retirement");
                    assert_eq!(
                        error,
                        format!("modeled {failing_barrier} directory barrier")
                    );
                    assert_eq!(std::fs::read(&journal).unwrap(), journal_bytes);
                    let mut expected_parents = vec![journal.clone()];
                    if matches!(failing_barrier, "account" | "device") {
                        expected_parents.push(store.path().to_path_buf());
                    }
                    if failing_barrier == "device" {
                        expected_parents.push(device.clone());
                    }
                    assert_eq!(parent_barriers, expected_parents);
                    if failing_barrier == "journal" {
                        assert_eq!(registry_imports, 0);
                        assert!(!store.path().exists());
                        assert!(!device.exists());
                        assert!(!registry.exists());
                    } else {
                        assert_eq!(registry_imports, 1);
                        assert_eq!(
                            failed_registry_barriers,
                            usize::from(matches!(
                                failing_barrier,
                                "registry" | "registry-ancestor"
                            ))
                        );
                        assert_eq!(
                            store.load().unwrap().public_key_hex(),
                            record.account_public_key
                        );
                        assert_eq!(
                            load_device_identity(&enrollment_device_root(&record))
                                .unwrap()
                                .secret_key[..32],
                            record.approved.device_seed
                        );
                        let snapshot = crate::service::load_ui_snapshot_with_seed(
                            &registry_root,
                            &record.approved.account_seed,
                        )
                        .unwrap();
                        assert_eq!(
                            snapshot
                                .devices
                                .iter()
                                .find(|row| row.id == record.approved.devices[0].id),
                            Some(&record.approved.devices[0])
                        );
                        assert!(snapshot.devices.iter().any(|row| {
                            row.id == record.device_public_key && row.current && !row.revoked
                        }));
                        let registry_bytes = std::fs::read(&registry).unwrap();
                        if let Some(previous) = committed_registry.as_ref() {
                            assert_eq!(&registry_bytes, previous);
                        } else {
                            committed_registry = Some(registry_bytes);
                        }
                    }
                }

                drop(guard);
                let identity = recover_pending_enrollment(&store, &data, device_root.as_deref())
                    .unwrap()
                    .unwrap();
                assert_eq!(identity.public_key_hex(), record.account_public_key);
                assert!(!journal.exists());
                if let Some(previous) = committed_registry {
                    assert_eq!(std::fs::read(&registry).unwrap(), previous);
                }
                assert!(
                    recover_pending_enrollment(&store, &data, device_root.as_deref())
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}
