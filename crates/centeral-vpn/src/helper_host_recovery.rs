//! Read-only startup inspection of the original host approval receipts.
//! No helper, listener, Provider request, mutation or process observation is performed here.
#![forbid(unsafe_code)]

use crate::helper_client::HelperExitOutcome;
use crate::helper_protocol::Access;
use centeral_sdk::protocol::SessionPeerRecord;
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNodeGrant};
use rustix::fs::{self, Dir, Mode, OFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
#[path = "host_recovery_frontend.rs"]
mod frontend;
pub use frontend::{
    HostRecoveryOutcome, HostRecoveryOwner, OriginalProviderClosure, start_host_recovery,
};
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

type Result<T> = std::result::Result<T, String>;
const MAX_APPROVALS: usize = 4096;
const MAX_FILES_PER_APPROVAL: usize = 256;
const MAX_FILE_BYTES: u64 = 65_536;
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct HostRecoveryDebt {
    pub approval_directory: PathBuf,
    pub session_id: Option<String>,
    pub owner_account: Option<String>,
    pub reason: String,
}
#[derive(Clone, Debug, Default)]
pub struct HostRecoveryInspection {
    pub approvals_checked: usize,
    pub clean_approvals: usize,
    pub historical_failures: usize,
    pub debts: Vec<HostRecoveryDebt>,
}
impl HostRecoveryInspection {
    pub fn has_debt(&self) -> bool {
        !self.debts.is_empty()
    }
    pub fn blocker_message(&self) -> Option<String> {
        self.debts.first().map(|debt| {
            format!(
                "Earlier VPN approval needs exact cleanup reconciliation: {} ({})",
                debt.approval_directory.display(),
                debt.reason
            )
        })
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalRecord {
    version: u32,
    owner_account: String,
    session_id: String,
    peer: SessionPeerRecord,
    grant: ExitNodeGrant,
    helper_access: Access,
    #[serde(default)]
    provider_identity: Option<centeral_sdk::underlay::UnderlayProviderIdentity>,
}
impl ApprovalRecord {
    fn validate(&self, directory_name: &str, expected_account: Option<&str>) -> Result<()> {
        if !matches!(self.version, 1 | 2)
            || (self.version == 2 && self.provider_identity.is_none())
            || (self.version == 1 && self.provider_identity.is_some())
            || self.provider_identity.as_ref().is_some_and(|identity| {
                identity.account_id != self.owner_account
                    || !identifier(&identity.provider_instance_id)
                    || identity.provider_generation == 0
                    || identity.provider_uid != rustix::process::getuid().as_raw()
                    || identity.provider_pid == 0
            })
            || !hex(&self.owner_account, 64)
            || expected_account.is_some_and(|expected| expected != self.owner_account)
            || !identifier(&self.session_id)
            || self.peer.session_id != self.session_id
            || self.peer.initiated_by_local
            || !hex(&self.peer.account_public_key, 64)
            || !identifier(&self.peer.device_id)
            || self.grant.grant_id != directory_name
            || self.grant.account_public_key != self.peer.account_public_key
            || self.grant.device_id != self.peer.device_id
            || self.grant.expires_at_unix_seconds == 0
        {
            return Err("Approval account, session or peer binding is inconsistent".into());
        }
        let access = match self.grant.destination_policy {
            ExitDestinationPolicy::InternetOnly => Access::InternetOnly,
            ExitDestinationPolicy::InternetAndPrivateNetworks => Access::InternetAndPrivateNetworks,
        };
        if access != self.helper_access {
            return Err("Approval helper access changed".into());
        }
        Ok(())
    }
}
fn hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Inspect one owned host-audit root without creating it or obtaining any mutable owner.
/// A result is a bounded point-in-time observation, not authority to restore a lost helper owner.
/// Capacity/read errors are explicit; no skipped tail can produce a clean result.
pub fn inspect_host_recovery(
    directory: &Path,
    expected_account: Option<&str>,
) -> Result<HostRecoveryInspection> {
    if expected_account.is_some_and(|account| !hex(account, 64)) {
        return Err("Expected host account is invalid".into());
    }
    let uid = rustix::process::getuid().as_raw();
    if uid != rustix::process::geteuid().as_raw() {
        return Err("Host audit inspection must use the ordinary caller identity".into());
    }
    let root = open_directory(directory, uid)?;
    let mut result = HostRecoveryInspection::default();
    let mut remaining = MAX_READ_BYTES;
    let mut entries = 0usize;
    for entry in Dir::read_from(&root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        entries += 1;
        if entries > MAX_APPROVALS {
            return Err(
                "Host audit inspection exceeded its bounded approval page; history was preserved"
                    .into(),
            );
        }
        let name = name
            .to_str()
            .map_err(|_| "Host audit contains a non-UTF8 entry")?;
        let path = directory.join(name);
        let mut debt = HostRecoveryDebt {
            approval_directory: path,
            session_id: None,
            owner_account: None,
            reason: "Approval has no matching complete cleanup receipt".into(),
        };
        result.approvals_checked += 1;
        if !hex(name, 32) {
            debt.reason = "Unexpected host audit entry; preserved without interpretation".into();
            result.debts.push(debt);
            continue;
        }
        let child = match fs::openat(&root, name, directory_flags(), Mode::empty()) {
            Ok(child) => child,
            Err(_) => {
                debt.reason = "Approval directory cannot be read without following a link".into();
                result.debts.push(debt);
                continue;
            }
        };
        if let Err(reason) = validate_directory(&child, uid) {
            debt.reason = reason;
            result.debts.push(debt);
            continue;
        }
        let approval_value: serde_json::Value =
            match read_record(&child, "helper-approval.json", uid, &mut remaining) {
                Ok(value) => value,
                Err(reason) => {
                    debt.reason = reason;
                    result.debts.push(debt);
                    continue;
                }
            };
        let approval_digest: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&approval_value).map_err(|e| e.to_string())?).into();
        let approval: ApprovalRecord =
            match serde_json::from_value(approval_value).map_err(|e| e.to_string()) {
                Ok(value) => value,
                Err(reason) => {
                    debt.reason = reason;
                    result.debts.push(debt);
                    continue;
                }
            };
        debt.session_id = Some(approval.session_id.clone());
        debt.owner_account = Some(approval.owner_account.clone());
        if let Err(reason) = approval.validate(name, expected_account) {
            debt.reason = reason;
            result.debts.push(debt);
            continue;
        }
        let mut receipt_count = 0usize;
        let mut file_count = 0usize;
        let mut clean = false;
        let mut invalid = None;
        for receipt in Dir::read_from(&child).map_err(|e| e.to_string())? {
            let receipt = receipt.map_err(|e| e.to_string())?;
            let name = receipt.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            file_count += 1;
            if file_count > MAX_FILES_PER_APPROVAL {
                return Err("Host approval inspection exceeded its bounded file page; history was preserved".into());
            }
            let name = name
                .to_str()
                .map_err(|_| "Host approval has a non-UTF8 receipt name")?;
            if name.starts_with("helper-recovery-outcome-") {
                receipt_count += 1;
                let valid_name = name
                    .strip_prefix("helper-recovery-outcome-")
                    .and_then(|v| v.strip_suffix(".json"))
                    .is_some_and(|id| hex(id, 32));
                if !valid_name {
                    invalid = Some("Recovery receipt identity changed".into());
                    continue;
                }
                let checked = (|| -> Result<bool> {
                    let outcome: HostRecoveryOutcome =
                        read_record(&child, name, uid, &mut remaining)?;
                    let open: crate::helper_protocol::OpenRequest =
                        read_record(&child, "helper-open-intent.json", uid, &mut remaining)?;
                    open.validate(
                        approval.helper_access,
                        crate::helper_protocol::MAX_LEASE_SECONDS,
                    )
                    .map_err(|e| e.to_string())?;
                    let offer = frontend::optional_record::<crate::helper_protocol::NetworkOffer>(
                        &child,
                        "helper-offer.json",
                        uid,
                        &mut remaining,
                    )?;
                    if let Some(offer) = &offer {
                        offer.validate(&open, uid).map_err(|e| e.to_string())?;
                    }
                    if !outcome.errors.is_empty() {
                        result.historical_failures += 1;
                    }
                    Ok(outcome.validates(&approval, approval_digest, uid, &open, offer.as_ref()))
                })();
                match checked {
                    Ok(true) => clean = true,
                    Ok(false) => {}
                    Err(reason) => invalid = Some(reason),
                }
                continue;
            }
            if !name.starts_with("helper-outcome-") {
                continue;
            }
            receipt_count += 1;
            let valid_name = name
                .strip_prefix("helper-outcome-")
                .and_then(|v| v.strip_suffix(".json"))
                .is_some_and(|id| hex(id, 32));
            if !valid_name {
                invalid = Some("Cleanup receipt name is not an original generated identity".into());
                continue;
            }
            let outcome: HelperExitOutcome = match read_record(&child, name, uid, &mut remaining) {
                Ok(outcome) => outcome,
                Err(reason) => {
                    invalid = Some(reason);
                    continue;
                }
            };
            if outcome.session_id != approval.session_id {
                invalid = Some("Cleanup receipt belongs to another session".into());
                continue;
            }
            if outcome.terminal_error.is_some() {
                result.historical_failures += 1;
            }
            if !outcome.helper_started
                && (outcome.child_wait_observed
                    || outcome.helper_exit_code.is_some()
                    || outcome.helper_closed_receipt.is_some()
                    || outcome.network_never_activated)
            {
                invalid = Some("Cleanup receipt contains contradictory helper ownership".into());
                continue;
            }
            // Reuse the actual frontend's receipt predicate; a historic child wait alone is insufficient.
            clean |= outcome.clean();
        }
        if let Some(reason) = invalid {
            debt.reason = reason;
            result.debts.push(debt);
        } else if clean {
            result.clean_approvals += 1;
        } else {
            if receipt_count == 0 {
                debt.reason = "Approval has no recorded cleanup outcome".into();
            }
            result.debts.push(debt);
        }
    }
    Ok(result)
}
fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}
fn open_directory(path: &Path, uid: u32) -> Result<OwnedFd> {
    if !path.is_absolute() {
        return Err("Host audit directory must be absolute".into());
    }
    let mut current = fs::open("/", directory_flags(), Mode::empty()).map_err(|e| e.to_string())?;
    let mut count = 0;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                current = fs::openat(&current, name, directory_flags(), Mode::empty())
                    .map_err(|e| e.to_string())?;
                count += 1;
            }
            _ => return Err("Host audit path must not contain traversal components".into()),
        }
    }
    if count == 0 {
        return Err("Filesystem root is not a host audit directory".into());
    }
    validate_directory(&current, uid)?;
    Ok(current)
}
fn validate_directory(directory: &OwnedFd, uid: u32) -> Result<()> {
    let stat = fs::fstat(directory).map_err(|e| e.to_string())?;
    // Earlier host-created directories used the caller umask. Read-only inspection accepts
    // owned 0755/0700 directories, but never a directory writable by another identity.
    if stat.st_uid != uid || stat.st_mode & 0o170000 != 0o040000 || stat.st_mode & 0o022 != 0 {
        return Err("Host audit directory owner or write permissions changed".into());
    }
    Ok(())
}
fn read_record<T: serde::de::DeserializeOwned>(
    directory: &OwnedFd,
    name: &str,
    uid: u32,
    remaining: &mut u64,
) -> Result<T> {
    let fd = fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(
        |_| "Approval or cleanup record is missing or cannot be read without following a link",
    )?;
    let before = fs::fstat(&fd).map_err(|e| e.to_string())?;
    if before.st_uid != uid
        || before.st_mode & 0o170000 != 0o100000
        || before.st_mode & 0o7777 != 0o600
        || before.st_nlink != 1
        || before.st_size < 0
        || before.st_size as u64 > MAX_FILE_BYTES
    {
        return Err(
            "Approval or cleanup record is not a bounded owned private regular file".into(),
        );
    }
    let mut file = File::from(fd);
    if before.st_size as u64 > *remaining {
        return Err("Host audit read budget exceeded; records were preserved".into());
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES || bytes.len() as u64 > *remaining {
        return Err("Host audit read budget exceeded; records were preserved".into());
    }
    *remaining -= bytes.len() as u64;
    let after = fs::fstat(&file).map_err(|e| e.to_string())?;
    if before.st_size != after.st_size
        || before.st_mtime != after.st_mtime
        || before.st_mtime_nsec != after.st_mtime_nsec
        || after.st_nlink != 1
        || bytes.len() as u64 != after.st_size as u64
    {
        return Err("Host audit record changed during read-only inspection".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        "Approval or cleanup record is unparseable; preserved for reconciliation".into()
    })
}

#[cfg(test)]
#[path = "helper_host_recovery_tests.rs"]
mod tests;
