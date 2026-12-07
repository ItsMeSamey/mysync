//! Child of helper_host::recovery; reuses its bounded descriptor-relative approval reader.
//! Explicit user recovery only. Engine startup must call inspect_host_recovery instead.
use super::*;
use crate::helper_launcher::{ChildCompletion, HelperChild, launch_recovery_with_ordinary_consent};
use crate::host_recovery_protocol::{
    self as wire, RecoveryReceipt, RecoveryReply, RecoveryRequest,
};
use centeral_sdk::Client;
use centeral_sdk::underlay::UnderlayProviderIdentity;
use serde::Serialize;
use std::io::Write;
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginalProviderClosure {
    Confirmed,
    HistoricalBindingUnavailable,
    OriginalGenerationUnavailable,
    Pending,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRecoveryOutcome {
    pub version: u32,
    pub approval_digest: [u8; 32],
    pub owner_account: String,
    pub session_id: String,
    pub request: RecoveryRequest,
    pub local: Option<RecoveryReceipt>,
    pub original_provider: OriginalProviderClosure,
    /// This is the NEW recovery helper. No old Child wait is synthesized by recovery.
    pub recovery_child_joined: bool,
    pub recovery_child_exit_code: Option<i32>,
    pub historical_child_wait_not_inferred: bool,
    pub audit_confirmed: bool,
    pub errors: Vec<String>,
}
impl HostRecoveryOutcome {
    pub(super) fn validates(
        &self,
        approval: &ApprovalRecord,
        digest: [u8; 32],
        uid: u32,
        open: &crate::helper_protocol::OpenRequest,
        offer: Option<&crate::helper_protocol::NetworkOffer>,
    ) -> bool {
        self.version == 1
            && self.approval_digest == digest
            && self.owner_account == approval.owner_account
            && self.session_id == approval.session_id
            && self.request.open_nonce == open.request_nonce
            && self.request.expected_lease == offer.map(|offer| offer.lease_id)
            && self
                .local
                .as_ref()
                .is_some_and(|receipt| receipt.validates(&self.request, uid))
            && self.original_provider == OriginalProviderClosure::Confirmed
            && approval.provider_identity.is_some()
            && self.recovery_child_joined
            && self.audit_confirmed
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryIntent {
    version: u32,
    approval_digest: [u8; 32],
    owner_account: String,
    session_id: String,
    provider_identity: Option<UnderlayProviderIdentity>,
    request: RecoveryRequest,
}
struct Shared {
    directory: OwnedFd,
    _lock: OwnedFd,
    _host_guard: super::super::OwnerGuard,
    approval: ApprovalRecord,
    intent: RecoveryIntent,
    child: tokio::sync::Mutex<Option<HelperChild>>,
    outcome: Mutex<HostRecoveryOutcome>,
}
#[must_use = "retain and join the original recovery worker/helper; a cancelled wait is not closure"]
pub struct HostRecoveryOwner {
    shared: Arc<Shared>,
    task: Option<JoinHandle<HostRecoveryOutcome>>,
    completion: Option<HostRecoveryOutcome>,
}
impl HostRecoveryOwner {
    pub async fn wait(&mut self) -> Result<HostRecoveryOutcome> {
        if let Some(outcome) = &self.completion {
            return Ok(outcome.clone());
        }
        let task = self.task.as_mut().ok_or(
            "Original recovery worker result is unavailable; retained child still requires joining",
        )?;
        let result = task.await;
        self.task.take();
        match result {
            Ok(outcome) => {
                self.completion = Some(outcome.clone());
                Ok(outcome)
            }
            Err(_) => Err(
                "Recovery worker failed; original child and audit ownership remain retained".into(),
            ),
        }
    }
    /// A failed worker does not discard its child. This joins only the actual retained NEW helper;
    /// it never upgrades a missing kernel receipt or old Provider closure into success.
    pub async fn join_after_worker_failure(&mut self, deadline: Instant) -> Result<bool> {
        if self.task.is_some() {
            return Err("Join original recovery worker first".into());
        }
        let mut child = self.shared.child.lock().await;
        let Some(child) = child.as_mut() else {
            return Ok(true);
        };
        match child
            .wait_until_exit(deadline)
            .await
            .map_err(|e| e.to_string())?
        {
            ChildCompletion::Pending { .. } => Ok(false),
            ChildCompletion::Exited(status) => {
                let mut outcome = self
                    .shared
                    .outcome
                    .lock()
                    .map_err(|_| "Recovery result lock failed")?;
                outcome.recovery_child_joined = true;
                outcome.recovery_child_exit_code = status.code();
                Ok(true)
            }
        }
    }
}
/// The caller must obtain this owner from an explicit recovery action, never background startup.
/// The exact per-approval lock and retained host guard exclude a competing ordinary host actor.
pub fn start_host_recovery(directory: &Path, client: Client) -> Result<HostRecoveryOwner> {
    tokio::runtime::Handle::try_current()
        .map_err(|_| "VPN recovery needs the existing application runtime")?;
    if !matches!(
        client.app_id(),
        "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
    ) {
        return Err("VPN recovery requires the original built-in application identity".into());
    }
    let uid = rustix::process::getuid().as_raw();
    if uid == 0 || uid != rustix::process::geteuid().as_raw() {
        return Err("VPN recovery frontend must remain unprivileged".into());
    }
    if super::super::HOST_OWNED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("A VPN host/recovery actor is already owned".into());
    }
    let guard = super::super::OwnerGuard;
    let fd = open_directory(directory, uid)?;
    let lock = fs::openat(
        &fd,
        "host-recovery.lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| e.to_string())?;
    let stat = fs::fstat(&lock).map_err(|e| e.to_string())?;
    if stat.st_uid != uid
        || stat.st_mode & 0o170000 != 0o100000
        || stat.st_mode & 0o7777 != 0o600
        || stat.st_nlink != 1
        || stat.st_size != 0
    {
        return Err("Recovery lock identity changed".into());
    }
    fs::flock(&lock, fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| "Original approval recovery is still owned")?;
    let mut remaining = MAX_READ_BYTES;
    let value: serde_json::Value = read_record(&fd, "helper-approval.json", uid, &mut remaining)?;
    let approval: ApprovalRecord =
        serde_json::from_value(value.clone()).map_err(|_| "Original approval cannot be decoded")?;
    approval.validate(
        directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Invalid approval directory")?,
        None,
    )?;
    let digest: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&value).map_err(|e| e.to_string())?).into();
    let open: crate::helper_protocol::OpenRequest =
        read_record(&fd, "helper-open-intent.json", uid, &mut remaining)?;
    open.validate(
        approval.helper_access,
        crate::helper_protocol::MAX_LEASE_SECONDS,
    )
    .map_err(|e| e.to_string())?;
    let offer: Option<crate::helper_protocol::NetworkOffer> =
        optional_record(&fd, "helper-offer.json", uid, &mut remaining)?;
    if let Some(offer) = &offer {
        offer.validate(&open, uid).map_err(|e| e.to_string())?;
    }
    let mut request_id = [0u8; 16];
    getrandom::fill(&mut request_id).map_err(|_| "Cannot allocate recovery correlation")?;
    let mut intent = RecoveryIntent {
        version: 1,
        approval_digest: digest,
        owner_account: approval.owner_account.clone(),
        session_id: approval.session_id.clone(),
        provider_identity: approval.provider_identity.clone(),
        request: RecoveryRequest {
            request_id,
            open_nonce: open.request_nonce,
            expected_lease: offer.as_ref().map(|offer| offer.lease_id),
        },
    };
    let saved = match optional_record::<RecoveryIntent>(
        &fd,
        "host-recovery-intent.json",
        uid,
        &mut remaining,
    )? {
        Some(saved) => Some(saved),
        None => staged_intent(&fd, uid)?,
    };
    if let Some(saved) = saved {
        if saved.version != 1
            || saved.approval_digest != intent.approval_digest
            || saved.owner_account != intent.owner_account
            || saved.session_id != intent.session_id
            || saved.provider_identity != intent.provider_identity
            || saved.request.open_nonce != intent.request.open_nonce
            || saved.request.expected_lease != intent.request.expected_lease
        {
            return Err("Original recovery intent differs; no new helper launched".into());
        }
        // Reuse the same exact idempotent cleanup target after acquiring the original owner lock.
        // The root allocator independently refuses another live helper; never select a new lease.
        intent = saved;
    }
    // Sync and publish the original complete staged intent, or reuse the exact published one.
    // No helper can be launched before this durable publication succeeds.
    durable(&fd, "host-recovery-intent.json", &intent)?;
    let outcome = HostRecoveryOutcome {
        version: 1,
        approval_digest: digest,
        owner_account: approval.owner_account.clone(),
        session_id: approval.session_id.clone(),
        request: intent.request.clone(),
        local: None,
        original_provider: OriginalProviderClosure::Pending,
        recovery_child_joined: false,
        recovery_child_exit_code: None,
        historical_child_wait_not_inferred: true,
        audit_confirmed: false,
        errors: Vec::new(),
    };
    let shared = Arc::new(Shared {
        directory: fd,
        _lock: lock,
        _host_guard: guard,
        approval,
        intent,
        child: tokio::sync::Mutex::new(None),
        outcome: Mutex::new(outcome),
    });
    let state = Arc::clone(&shared);
    let task = tokio::spawn(async move { run(state, client).await });
    Ok(HostRecoveryOwner {
        shared,
        task: Some(task),
        completion: None,
    })
}
async fn run(state: Arc<Shared>, client: Client) -> HostRecoveryOutcome {
    let local = async {
        let mut child = launch_recovery_with_ordinary_consent().map_err(|e| e.to_string())?;
        // Retain child before any fallible transport/runtime operation.
        let socket = child.take_transport();
        *state.child.lock().await = Some(child);
        let socket = socket.map_err(|e| e.to_string())?;
        let mut stream = tokio::net::UnixStream::from_std(socket).map_err(|e| e.to_string())?;
        let exchange = async {
            wire::write(&mut stream, &state.intent.request).await?;
            wire::read::<RecoveryReply>(&mut stream).await
        };
        let reply = tokio::time::timeout(Duration::from_secs(90), exchange)
            .await
            .map_err(|_| "Recovery response is unknown; original child must still join")?
            .map_err(|e| e.to_string())?;
        let _ = stream.shutdown().await;
        match reply {
            RecoveryReply::Closed(receipt)
                if receipt.validates(&state.intent.request, rustix::process::getuid().as_raw()) =>
            {
                Ok(receipt)
            }
            RecoveryReply::Closed(_) => {
                Err("Recovery receipt did not match original target".into())
            }
            RecoveryReply::Failed { request_id, .. }
                if request_id == state.intent.request.request_id =>
            {
                Err("Original helper could not prove resource cleanup".into())
            }
            _ => Err("Recovery response identity changed".into()),
        }
    }
    .await;
    match local {
        Ok(receipt) => state.outcome.lock().expect("owned recovery result").local = Some(receipt),
        Err(error) => state
            .outcome
            .lock()
            .expect("owned recovery result")
            .errors
            .push(error),
    }
    // No signal, reset or replacement helper. Every outcome retains the actual child until wait.
    loop {
        let result = {
            let mut child = state.child.lock().await;
            match child.as_mut() {
                None => break,
                Some(child) => {
                    child
                        .wait_until_exit(Instant::now() + Duration::from_secs(1))
                        .await
                }
            }
        };
        match result {
            Ok(ChildCompletion::Pending { .. }) => {}
            Ok(ChildCompletion::Exited(status)) => {
                let mut outcome = state.outcome.lock().expect("owned recovery result");
                outcome.recovery_child_joined = true;
                outcome.recovery_child_exit_code = status.code();
                if !status.success() {
                    outcome
                        .errors
                        .push("Recovery helper exited unsuccessfully".into());
                }
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let provider = close_original_provider(&state, client).await;
    state
        .outcome
        .lock()
        .expect("owned recovery result")
        .original_provider = provider;
    let mut outcome = state.outcome.lock().expect("owned recovery result").clone();
    let mut suffix = [0u8; 16];
    if getrandom::fill(&mut suffix).is_ok() {
        let name = format!(
            "helper-recovery-outcome-{}.json",
            suffix
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        outcome.audit_confirmed = true;
        if let Err(error) = durable(&state.directory, &name, &outcome) {
            outcome.audit_confirmed = false;
            outcome.errors.push(error);
        }
    }
    *state.outcome.lock().expect("owned recovery result") = outcome.clone();
    outcome
}
async fn close_original_provider(state: &Shared, client: Client) -> OriginalProviderClosure {
    let Some(original) = &state.approval.provider_identity else {
        return OriginalProviderClosure::HistoricalBindingUnavailable;
    };
    let Ok(client) = client.pin_provider_generation().await else {
        return OriginalProviderClosure::OriginalGenerationUnavailable;
    };
    let Ok(current) = client.underlay_provider_identity().await else {
        return OriginalProviderClosure::OriginalGenerationUnavailable;
    };
    if &current != original || current.account_id != state.approval.owner_account {
        return OriginalProviderClosure::OriginalGenerationUnavailable;
    }
    let Ok(peer) = client.session_peer(&state.approval.session_id).await else {
        return OriginalProviderClosure::Pending;
    };
    if peer != state.approval.peer {
        return OriginalProviderClosure::Pending;
    }
    if client.underlay_provider_identity().await.ok().as_ref() != Some(original) {
        return OriginalProviderClosure::OriginalGenerationUnavailable;
    }
    // Await this exact original dispatch. No new Provider instance or session is substituted.
    if client
        .close_session(&state.approval.session_id)
        .await
        .is_ok()
    {
        OriginalProviderClosure::Confirmed
    } else {
        OriginalProviderClosure::Pending
    }
}
pub(super) fn optional_record<T: serde::de::DeserializeOwned>(
    directory: &OwnedFd,
    name: &str,
    uid: u32,
    remaining: &mut u64,
) -> Result<Option<T>> {
    match fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(_) => read_record(directory, name, uid, remaining).map(Some),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err("Original recovery record cannot be read safely".into()),
    }
}
fn durable(directory: &OwnedFd, name: &str, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Recovery receipt exceeded its bound".into());
    }
    let uid = rustix::process::getuid().as_raw();
    if let Some((fd, saved)) = owned_bytes(directory, name, uid)? {
        if serde_json::from_slice::<serde_json::Value>(&saved).ok()
            != serde_json::from_slice::<serde_json::Value>(&bytes).ok()
        {
            return Err("Published recovery record differs; preserved without replacement".into());
        }
        fs::fsync(&fd)
            .and_then(|()| fs::fsync(directory))
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let next = format!(".{name}.next");
    if let Some((fd, saved)) = owned_bytes(directory, &next, uid)? {
        if serde_json::from_slice::<serde_json::Value>(&saved).ok()
            != serde_json::from_slice::<serde_json::Value>(&bytes).ok()
        {
            return Err("Retained staged recovery record differs; preserved".into());
        }
        fs::fsync(&fd).map_err(|e| e.to_string())?;
    } else {
        let fd = fs::openat(
            directory,
            next.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| e.to_string())?;
        let mut file = File::from(fd);
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| e.to_string())?;
    }
    fs::renameat_with(
        directory,
        next.as_str(),
        directory,
        name,
        fs::RenameFlags::NOREPLACE,
    )
    .map_err(|e| e.to_string())?;
    fs::fsync(directory).map_err(|e| e.to_string())
}

/// Only a never-published malformed temporary intent may be moved aside. Complete intents keep
/// their exact request ID; unknown schema/foreign identity remains debt. Failed bytes are retained.
fn staged_intent(directory: &OwnedFd, uid: u32) -> Result<Option<RecoveryIntent>> {
    const NEXT: &str = ".host-recovery-intent.json.next";
    let Some((fd, bytes)) = owned_bytes(directory, NEXT, uid)? else {
        return Ok(None);
    };
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        return serde_json::from_value(value)
            .map(Some)
            .map_err(|_| "Retained intent schema is unknown; preserved".into());
    }
    // No launch occurs before publication. The exclusive approval lock excludes another writer;
    // rename the exact owned incomplete temp to immutable failure evidence, never overwrite it.
    let mut suffix = [0u8; 16];
    getrandom::fill(&mut suffix).map_err(|_| "Cannot retain interrupted intent evidence")?;
    let failed = format!(
        ".host-recovery-intent.failed-{}.json",
        suffix
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    fs::fsync(&fd).map_err(|e| e.to_string())?;
    fs::renameat_with(
        directory,
        NEXT,
        directory,
        failed.as_str(),
        fs::RenameFlags::NOREPLACE,
    )
    .map_err(|e| e.to_string())?;
    fs::fsync(directory).map_err(|e| e.to_string())?;
    Ok(None)
}
fn owned_bytes(directory: &OwnedFd, name: &str, uid: u32) -> Result<Option<(OwnedFd, Vec<u8>)>> {
    let fd = match fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let before = fs::fstat(&fd).map_err(|e| e.to_string())?;
    if before.st_uid != uid
        || before.st_mode & 0o170000 != 0o100000
        || before.st_mode & 0o7777 != 0o600
        || before.st_nlink != 1
        || before.st_size < 0
        || before.st_size as u64 > MAX_FILE_BYTES
    {
        return Err("Retained recovery record is not an owned private bounded file".into());
    }
    let mut file = File::from(fd);
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let after = fs::fstat(&file).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES
        || before.st_size != after.st_size
        || bytes.len() as u64 != after.st_size as u64
        || before.st_mtime != after.st_mtime
        || before.st_mtime_nsec != after.st_mtime_nsec
        || after.st_nlink != 1
    {
        return Err("Retained recovery record changed while read".into());
    }
    Ok(Some((file.into(), bytes)))
}

#[cfg(test)]
#[path = "host_recovery_frontend_tests.rs"]
mod tests;
