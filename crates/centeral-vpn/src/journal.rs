//! Private Linux durable admission journal. It never restores a Provider owner or dispatches Open.
#![forbid(unsafe_code)]

use super::client::{AdmissionJournal, Failure, Intent, ProviderBinding, Request, SystemDnsReview};
use centeral_sdk::protocol::{SessionOperationId, SessionRecord, SessionStatus};
use centeral_sdk::underlay::{UnderlayPhase, UnderlayStatus};
use centeral_sdk::vpn::ExitDestinationPolicy;
use rustix::fs::{self, AtFlags, Dir, FlockOperation, Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

const STATE: &str = "admission.json";
const NEXT: &str = "admission.next";
const LOCK: &str = "admission.lock";
const RECEIPT_NEXT: &str = "retirement.next";
const MAX_BYTES: u64 = 32 * 1024;
const MAX_PAGE: usize = 64;
const FORMAT: &str = "centeral.vpn.admission.v1";
type Result<T> = std::result::Result<T, JournalError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalError {
    Io,
    UnsafePath,
    ForeignContent,
    Busy,
    InvalidInput,
    PendingIntent,
    ConflictingOperation,
    Exhausted,
    UncertainWrite,
    Worker,
}
impl std::fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Io => "VPN recovery state could not be read or saved",
            Self::UnsafePath => "VPN recovery storage is not a supported private directory",
            Self::ForeignContent => "VPN recovery state is invalid or belongs to another context",
            Self::Busy => "VPN recovery state is already in use",
            Self::InvalidInput => "The VPN operation is invalid",
            Self::PendingIntent => "A previous VPN operation still needs recovery",
            Self::ConflictingOperation => {
                "The VPN operation does not match the retained recovery state"
            }
            Self::Exhausted => "VPN operation identifiers are exhausted",
            Self::UncertainWrite => "The VPN recovery-state write could not be confirmed",
            Self::Worker => "The VPN recovery worker did not complete",
        })
    }
}
impl From<std::io::Error> for JournalError {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}
impl From<rustix::io::Errno> for JournalError {
    fn from(_: rustix::io::Errno) -> Self {
        Self::Io
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingRecord {
    pub operation: SessionOperationId,
    pub own_account: String,
    pub owner_epoch: u64,
    pub exit_account: String,
    pub exit_device: String,
    pub access: ExitDestinationPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_dns: Option<SystemDnsReview>,
    pub session_id: Option<String>,
    /// Old records remain readable but cannot authorize startup mutation.
    #[serde(default)]
    pub provider: Option<ProviderBinding>,
    #[serde(default)]
    pub recovery: RecoveryProgress,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRetirementEvidence {
    Acknowledged,
    ObservedBarrier,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryProgress {
    pub disable_requested: bool,
    pub session: Option<SessionRecord>,
    pub underlay: Option<UnderlayStatus>,
    pub underlay_retired_through: Option<u64>,
    pub session_retire_requested: bool,
    pub session_retired: Option<SessionRetirementEvidence>,
}
impl RecoveryProgress {
    fn follows(&self, old: &Self) -> bool {
        let session_preserved = old.session.as_ref().is_none_or(|prior| {
            self.session.as_ref().is_some_and(|current| {
                let mut expected = prior.clone();
                expected.status = current.status;
                expected == *current
                    && (!matches!(
                        prior.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    ) || matches!(
                        current.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    ))
            })
        });
        let underlay_preserved = old.underlay.as_ref().is_none_or(|prior| {
            self.underlay.as_ref().is_some_and(|current| {
                prior.binding == current.binding
                    && (prior.phase != UnderlayPhase::Closed || *prior == *current)
            })
        });
        session_preserved
            && underlay_preserved
            && (!old.disable_requested || self.disable_requested)
            && old
                .underlay_retired_through
                .is_none_or(|old| self.underlay_retired_through.is_some_and(|new| new >= old))
            && (!old.session_retire_requested || self.session_retire_requested)
            && old
                .session_retired
                .is_none_or(|old| self.session_retired == Some(old))
    }
    pub fn admission_closed(&self, operation: &SessionOperationId) -> bool {
        self.underlay_retired_through
            .is_some_and(|through| through >= operation.sequence)
            && self.session_retired.is_some()
    }
}
impl PendingRecord {
    fn from_request(operation: SessionOperationId, request: &Request) -> Self {
        Self {
            operation,
            own_account: request.own_account.clone(),
            owner_epoch: request.owner_epoch,
            exit_account: request.exit_account.clone(),
            exit_device: request.exit_device.clone(),
            access: request.access,
            system_dns: request.system_dns.clone(),
            session_id: None,
            provider: None,
            recovery: RecoveryProgress::default(),
        }
    }
    pub fn intent(&self) -> Intent {
        Intent {
            operation: self.operation.clone(),
            request: Request {
                own_account: self.own_account.clone(),
                owner_epoch: self.owner_epoch,
                exit_account: self.exit_account.clone(),
                exit_device: self.exit_device.clone(),
                access: self.access,
                system_dns: self.system_dns.clone(),
            },
        }
    }
    fn validate(&self) -> Result<()> {
        let public_id = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
        if !self.operation.is_valid()
            || self.intent().request.validate().is_err()
            || !public_id(&self.own_account)
            || !public_id(&self.exit_account)
            || !opaque_id(&self.exit_device)
            || self.session_id.as_deref().is_some_and(|v| !opaque_id(v))
        {
            return Err(JournalError::InvalidInput);
        }
        if let Some(provider) = &self.provider {
            if !provider.valid_for(&self.intent().request) {
                return Err(JournalError::InvalidInput);
            }
        } else if self.system_dns.is_some() || self.recovery != RecoveryProgress::default() {
            return Err(JournalError::InvalidInput);
        }
        if let Some(session) = &self.recovery.session
            && !self.matches_session(session)
        {
            return Err(JournalError::InvalidInput);
        }
        if let Some(status) = &self.recovery.underlay
            && (!self.matches_underlay(status)
                || (status.phase == UnderlayPhase::Closed && status.cleanup_pending))
        {
            return Err(JournalError::InvalidInput);
        }
        if self
            .recovery
            .underlay_retired_through
            .is_some_and(|through| through < self.operation.sequence)
            || (self.recovery.session_retire_requested
                && self.recovery.underlay_retired_through.is_none())
            || (self.recovery.session_retired.is_some()
                && self.recovery.underlay_retired_through.is_none())
            || (self.recovery.session_retired == Some(SessionRetirementEvidence::Acknowledged)
                && !self.recovery.session_retire_requested)
        {
            return Err(JournalError::InvalidInput);
        }
        Ok(())
    }
    pub fn matches_session(&self, session: &SessionRecord) -> bool {
        let Some(provider) = &self.provider else {
            return false;
        };
        self.intent()
            .request
            .matches_session(&provider.app_id, session)
            && self.session_id.as_ref().is_none_or(|id| *id == session.id)
    }
    pub fn matches_underlay(&self, status: &UnderlayStatus) -> bool {
        let Some(provider) = &self.provider else {
            return false;
        };
        let binding = &status.binding;
        binding.is_valid()
            && binding.provider_instance_id == provider.identity.provider_instance_id
            && binding.provider_generation == provider.identity.provider_generation
            && binding.account_id == provider.identity.account_id
            && binding.owner_app_id == provider.app_id
            && binding.operation_id == self.operation
            && binding
                .peer_account_id
                .eq_ignore_ascii_case(&self.exit_account)
            && binding.peer_id == self.exit_device
            && self
                .session_id
                .as_ref()
                .is_none_or(|id| *id == binding.session_id)
    }
}
fn opaque_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    namespace: String,
    /// The next sequence, never reused; u64::MAX is reserved as the exhausted sentinel.
    next_sequence: u64,
    pending: Option<PendingRecord>,
}
impl State {
    fn validate(&self) -> Result<()> {
        if !SessionOperationId::valid_namespace(&self.namespace) || self.next_sequence == 0 {
            return Err(JournalError::ForeignContent);
        }
        if let Some(pending) = &self.pending {
            pending
                .validate()
                .map_err(|_| JournalError::ForeignContent)?;
            if pending.operation.namespace != self.namespace
                || pending.operation.sequence.checked_add(1) != Some(self.next_sequence)
            {
                return Err(JournalError::ForeignContent);
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWrite {
    format: String,
    uid: u32,
    previous: Option<State>,
    current: State,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetirementReceipt {
    format: String,
    uid: u32,
    /// Acknowledgment of the original operation's retirement, not route/exclusion cleanup.
    pub retired: PendingRecord,
}
pub struct HistoryPage {
    pub records: Vec<RetirementReceipt>,
    /// Pass this exact opaque key to the next page. None means no further entries were observed.
    pub next_after: Option<String>,
}

struct Storage {
    directory: OwnedFd,
    _lock: OwnedFd,
    uid: u32,
    #[cfg(test)]
    fail: Option<FailPoint>,
}
/// Clones retain the same exclusive lock and serialized writer. No credential fields are stored.
#[derive(Clone)]
pub struct OwnedAdmissionJournal {
    storage: Arc<Mutex<Storage>>,
}
impl OwnedAdmissionJournal {
    /// Caller creates this private directory. No chmod, fallback directory or path repair occurs.
    /// Opening does not replay a transaction or mutate admission state.
    pub fn open(directory: &Path) -> Result<Self> {
        let uid = rustix::process::getuid().as_raw();
        if rustix::process::geteuid().as_raw() != uid {
            return Err(JournalError::UnsafePath);
        }
        let directory = open_directory(directory, uid)?;
        let lock = match fs::openat(
            &directory,
            LOCK,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => {
                fs::fsync(&directory)?;
                fd
            }
            Err(rustix::io::Errno::EXIST) => fs::openat(
                &directory,
                LOCK,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )?,
            Err(error) => return Err(error.into()),
        };
        validate_file(&lock, uid)?;
        if fs::fstat(&lock)?.st_size != 0 {
            return Err(JournalError::ForeignContent);
        }
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| JournalError::Busy)?;
        let storage = Storage {
            directory,
            _lock: lock,
            uid,
            #[cfg(test)]
            fail: None,
        };
        // Preserve malformed/foreign state and transactions, with no attempted repair.
        let _ = storage.state()?;
        let _ = storage.transaction()?;
        let _ = storage.receipt_at(RECEIPT_NEXT)?;
        Ok(Self {
            storage: Arc::new(Mutex::new(storage)),
        })
    }
    async fn with_storage<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Storage) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let storage = self.storage.clone();
        // Even if this waiter is dropped, this finite task retains the lock until its write ends.
        // A later caller reloads/reconciles disk under that same lock; never allocates past ambiguity.
        tokio::task::spawn_blocking(move || {
            let mut storage = storage.lock().map_err(|_| JournalError::Worker)?;
            action(&mut storage)
        })
        .await
        .map_err(|_| JournalError::Worker)?
    }
    /// Read-only: includes a durable transaction's reserved intent after an uncertain pre-rename write.
    /// It does not prove that Open was sent or that the original Provider generation still exists.
    pub async fn pending(&self) -> Result<Option<PendingRecord>> {
        self.with_storage(|s| {
            let current = s.state()?;
            if let Some(tx) = s.transaction()? {
                s.validate_transition(&tx)?;
                if current.as_ref() != tx.previous.as_ref() && current.as_ref() != Some(&tx.current)
                {
                    return Err(JournalError::ConflictingOperation);
                }
                return Ok(tx.current.pending);
            }
            Ok(current.and_then(|state| state.pending))
        })
        .await
    }
    /// Finish a previously persisted write, without dispatching Provider requests. Allocation still
    /// rejects any resulting pending intent. The controller must separately reconcile its owner.
    pub async fn reconcile_write(&self) -> Result<()> {
        self.with_storage(|s| s.reconcile()).await
    }
    pub async fn record_recovery(
        &self,
        operation: &SessionOperationId,
        recovery: RecoveryProgress,
    ) -> Result<()> {
        let operation = operation.clone();
        self.with_storage(move |s| s.record_recovery(&operation, recovery))
            .await
    }
    /// Exact final receipt for this namespace's latest issued operation, if retired.
    /// An empty pending slot alone is not a route or helper cleanup receipt.
    pub async fn latest_retirement(&self) -> Result<Option<RetirementReceipt>> {
        self.with_storage(|s| {
            s.reconcile()?;
            let Some(state) = s.state()? else {
                return Ok(None);
            };
            if state.pending.is_some() || state.next_sequence <= 1 {
                return Ok(None);
            }
            s.receipt_at(&receipt_name(&SessionOperationId {
                namespace: state.namespace,
                sequence: state.next_sequence - 1,
            }))
        })
        .await
    }
    pub async fn history(&self, after: Option<String>, limit: usize) -> Result<HistoryPage> {
        if limit == 0
            || limit > MAX_PAGE
            || after.as_deref().is_some_and(|s| !receipt_name_valid(s))
        {
            return Err(JournalError::InvalidInput);
        }
        self.with_storage(move |s| s.history(after.as_deref(), limit))
            .await
    }
}
impl AdmissionJournal for OwnedAdmissionJournal {
    async fn allocate(&self, request: &Request) -> std::result::Result<Intent, Failure> {
        let request = request.clone();
        self.with_storage(move |s| s.allocate(request))
            .await
            .map_err(|_| Failure::Journal)
    }
    async fn allocate_bound(
        &self,
        request: &Request,
        provider: &ProviderBinding,
    ) -> std::result::Result<Intent, Failure> {
        let request = request.clone();
        let provider = provider.clone();
        self.with_storage(move |s| s.allocate_with_provider(request, Some(provider)))
            .await
            .map_err(|_| Failure::Journal)
    }
    async fn session_returned(
        &self,
        operation: &SessionOperationId,
        session_id: &str,
    ) -> std::result::Result<(), Failure> {
        let operation = operation.clone();
        let session_id = session_id.to_owned();
        self.with_storage(move |s| s.session_returned(&operation, &session_id))
            .await
            .map_err(|_| Failure::Journal)
    }
    async fn retired(&self, operation: &SessionOperationId) -> std::result::Result<(), Failure> {
        let operation = operation.clone();
        self.with_storage(move |s| s.retired(&operation))
            .await
            .map_err(|_| Failure::Journal)
    }
}

fn open_directory(path: &Path, uid: u32) -> Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(JournalError::UnsafePath);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut current = fs::open("/", flags, Mode::empty())?;
    let mut count = 0;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let child = fs::openat(&current, name, flags, Mode::empty())?;
                // The caller may have just created this component. Its entry must survive before
                // any future acknowledged admission; syncing the child alone is insufficient.
                fs::fsync(&current)?;
                current = child;
                count += 1;
            }
            _ => return Err(JournalError::UnsafePath),
        }
    }
    let stat = fs::fstat(&current)?;
    if count == 0 || stat.st_uid != uid || stat.st_mode & 0o7777 != 0o700 {
        return Err(JournalError::UnsafePath);
    }
    Ok(current)
}
fn validate_file(fd: &OwnedFd, uid: u32) -> Result<()> {
    let stat = fs::fstat(fd)?;
    if stat.st_uid != uid
        || stat.st_mode & 0o170000 != 0o100000
        || stat.st_mode & 0o7777 != 0o600
        || stat.st_nlink != 1
    {
        return Err(JournalError::ForeignContent);
    }
    Ok(())
}
fn receipt_name(operation: &SessionOperationId) -> String {
    format!(
        "retired-{}-{:020}.json",
        operation.namespace, operation.sequence
    )
}
fn receipt_name_valid(name: &str) -> bool {
    let Some(tail) = name
        .strip_prefix("retired-")
        .and_then(|s| s.strip_suffix(".json"))
    else {
        return false;
    };
    let Some((namespace, sequence)) = tail.split_once('-') else {
        return false;
    };
    SessionOperationId::valid_namespace(namespace)
        && sequence.len() == 20
        && sequence.bytes().all(|b| b.is_ascii_digit())
        && sequence.parse::<u64>().is_ok_and(|v| v != 0)
}
impl Storage {
    fn read<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let fd = match fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        validate_file(&fd, self.uid)?;
        let mut bytes = Vec::new();
        File::from(fd).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(JournalError::ForeignContent);
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| JournalError::ForeignContent)
    }
    fn document(&self, name: &str) -> Result<Option<StateWrite>> {
        let value: Option<StateWrite> = self.read(name)?;
        if let Some(value) = &value {
            if value.format != FORMAT || value.uid != self.uid {
                return Err(JournalError::ForeignContent);
            }
            value.current.validate()?;
            if let Some(previous) = &value.previous {
                previous.validate()?;
            }
        }
        Ok(value)
    }
    fn state(&self) -> Result<Option<State>> {
        Ok(self.document(STATE)?.map(|v| v.current))
    }
    fn transaction(&self) -> Result<Option<StateWrite>> {
        self.document(NEXT)
    }
    fn receipt_at(&self, name: &str) -> Result<Option<RetirementReceipt>> {
        let value: Option<RetirementReceipt> = self.read(name)?;
        if let Some(value) = &value {
            if value.format != FORMAT || value.uid != self.uid {
                return Err(JournalError::ForeignContent);
            }
            value
                .retired
                .validate()
                .map_err(|_| JournalError::ForeignContent)?;
            if name != RECEIPT_NEXT && receipt_name(&value.retired.operation) != name {
                return Err(JournalError::ForeignContent);
            }
        }
        Ok(value)
    }
    fn validate_transition(&self, tx: &StateWrite) -> Result<()> {
        tx.current.validate()?;
        let valid = match &tx.previous {
            None => {
                tx.current.next_sequence == 2
                    && tx
                        .current
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.operation.sequence == 1)
            }
            Some(old) if old.namespace == tx.current.namespace => {
                match (&old.pending, &tx.current.pending) {
                    (None, Some(new)) => {
                        new.session_id.is_none()
                            && new.operation.sequence == old.next_sequence
                            && old.next_sequence.checked_add(1) == Some(tx.current.next_sequence)
                    }
                    (Some(old_pending), Some(new)) => {
                        let mut expected = old_pending.clone();
                        expected.session_id = new.session_id.clone();
                        expected.recovery = new.recovery.clone();
                        old.next_sequence == tx.current.next_sequence
                            && old_pending
                                .session_id
                                .as_ref()
                                .is_none_or(|id| new.session_id.as_ref() == Some(id))
                            && new.recovery.follows(&old_pending.recovery)
                            && expected == *new
                    }
                    (Some(old_pending), None) => {
                        old.next_sequence == tx.current.next_sequence
                            && self
                                .receipt_at(&receipt_name(&old_pending.operation))?
                                .is_some_and(|r| r.retired == *old_pending)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(JournalError::ConflictingOperation)
        }
    }
    fn create<T: Serialize>(&mut self, name: &str, value: &T) -> Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|_| JournalError::InvalidInput)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(JournalError::InvalidInput);
        }
        let fd = fs::openat(
            &self.directory,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        validate_file(&fd, self.uid)?;
        let mut file = File::from(fd);
        file.write_all(&bytes)
            .map_err(|_| JournalError::UncertainWrite)?;
        self.inject(FailPoint::AfterWriteBeforeFileSync)?;
        file.sync_all().map_err(|_| JournalError::UncertainWrite)?;
        fs::fsync(&self.directory).map_err(|_| JournalError::UncertainWrite)?;
        Ok(())
    }
    fn sync_retained_file(&mut self, name: &str) -> Result<()> {
        let fd = fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        validate_file(&fd, self.uid)?;
        self.inject(FailPoint::BeforeRecoveryFileSync)?;
        fs::fsync(&fd).map_err(|_| JournalError::UncertainWrite)
    }
    fn reconcile(&mut self) -> Result<()> {
        let Some(tx) = self.transaction()? else {
            return Ok(());
        };
        self.validate_transition(&tx)?;
        // A complete temp document may have survived a failed create-time file fsync. Directory
        // fsync alone cannot make its contents durable before publication or pending retirement.
        self.sync_retained_file(NEXT)?;
        if tx.current.pending.is_none()
            && let Some(pending) = tx.previous.as_ref().and_then(|s| s.pending.as_ref())
        {
            self.sync_retained_file(&receipt_name(&pending.operation))?;
        }
        let current = self.state()?;
        if current.as_ref() == Some(&tx.current) {
            // Identical target after an uncertain directory sync: establish durability before cleanup.
            self.sync_retained_file(STATE)?;
            fs::fsync(&self.directory)?;
            fs::unlinkat(&self.directory, NEXT, AtFlags::empty())?;
            fs::fsync(&self.directory)?;
            return Ok(());
        }
        if current.as_ref() != tx.previous.as_ref() {
            return Err(JournalError::ConflictingOperation);
        }
        if current.is_none() {
            if self.any_receipt()? || self.receipt_at(RECEIPT_NEXT)?.is_some() {
                return Err(JournalError::ForeignContent);
            }
            fs::renameat_with(
                &self.directory,
                NEXT,
                &self.directory,
                STATE,
                RenameFlags::NOREPLACE,
            )?;
        } else {
            // Writers sharing this UID must honor the retained flock. The directory is mode 0700;
            // this journal makes no isolation claim against a malicious process with the same UID.
            fs::renameat(&self.directory, NEXT, &self.directory, STATE)?;
        }
        self.inject(FailPoint::AfterRename)?;
        fs::fsync(&self.directory).map_err(|_| JournalError::UncertainWrite)?;
        Ok(())
    }
    fn write_state(&mut self, previous: Option<State>, current: State) -> Result<()> {
        let tx = StateWrite {
            format: FORMAT.into(),
            uid: self.uid,
            previous,
            current,
        };
        self.validate_transition(&tx)?;
        if let Some(saved) = self.transaction()? {
            if saved != tx {
                return Err(JournalError::ConflictingOperation);
            }
        } else {
            self.create(NEXT, &tx)?;
        }
        self.inject(FailPoint::BeforeRename)?;
        self.reconcile()
    }
    fn allocate(&mut self, request: Request) -> Result<Intent> {
        self.allocate_with_provider(request, None)
    }
    fn allocate_with_provider(
        &mut self,
        request: Request,
        provider: Option<ProviderBinding>,
    ) -> Result<Intent> {
        // Existing durable transaction always reconciles before checking the pending admission.
        self.reconcile()?;
        let old = self.state()?;
        let (namespace, sequence) = match &old {
            Some(state) if state.pending.is_some() => return Err(JournalError::PendingIntent),
            Some(state) => (state.namespace.clone(), state.next_sequence),
            None => {
                // A lost state file must not quietly reset the operation namespace or overwrite audit.
                if self.any_receipt()? || self.receipt_at(RECEIPT_NEXT)?.is_some() {
                    return Err(JournalError::ForeignContent);
                }
                let mut random = [0u8; 16];
                getrandom::fill(&mut random).map_err(|_| JournalError::Io)?;
                (random.iter().map(|b| format!("{b:02x}")).collect(), 1)
            }
        };
        let next = sequence.checked_add(1).ok_or(JournalError::Exhausted)?;
        let mut pending = PendingRecord::from_request(
            SessionOperationId {
                namespace: namespace.clone(),
                sequence,
            },
            &request,
        );
        pending.provider = provider;
        pending.validate()?;
        if self
            .receipt_at(&receipt_name(&pending.operation))?
            .is_some()
        {
            return Err(JournalError::ConflictingOperation);
        }
        self.write_state(
            old,
            State {
                namespace,
                next_sequence: next,
                pending: Some(pending.clone()),
            },
        )?;
        Ok(pending.intent())
    }
    fn record_recovery(
        &mut self,
        operation: &SessionOperationId,
        recovery: RecoveryProgress,
    ) -> Result<()> {
        self.reconcile()?;
        let old = self.state()?.ok_or(JournalError::ConflictingOperation)?;
        let pending = old
            .pending
            .as_ref()
            .ok_or(JournalError::ConflictingOperation)?;
        if pending.operation != *operation
            || pending.provider.is_none()
            || !recovery.follows(&pending.recovery)
        {
            return Err(JournalError::ConflictingOperation);
        }
        let mut current = old.clone();
        let next = current.pending.as_mut().unwrap();
        if let Some(session) = &recovery.session {
            next.session_id = Some(session.id.clone());
        }
        if let Some(status) = &recovery.underlay {
            if next
                .session_id
                .as_ref()
                .is_some_and(|id| *id != status.binding.session_id)
            {
                return Err(JournalError::ConflictingOperation);
            }
            next.session_id = Some(status.binding.session_id.clone());
        }
        next.recovery = recovery;
        next.validate()?;
        if current == old {
            fs::fsync(&self.directory)?;
            return Ok(());
        }
        self.write_state(Some(old), current)
    }
    fn session_returned(&mut self, operation: &SessionOperationId, session_id: &str) -> Result<()> {
        if !operation.is_valid() || !opaque_id(session_id) {
            return Err(JournalError::InvalidInput);
        }
        self.reconcile()?;
        let old = self.state()?.ok_or(JournalError::ConflictingOperation)?;
        let pending = old
            .pending
            .as_ref()
            .ok_or(JournalError::ConflictingOperation)?;
        if pending.operation != *operation {
            return Err(JournalError::ConflictingOperation);
        }
        if let Some(saved) = &pending.session_id {
            return if saved == session_id {
                fs::fsync(&self.directory)?;
                Ok(())
            } else {
                Err(JournalError::ConflictingOperation)
            };
        }
        let mut current = old.clone();
        current.pending.as_mut().unwrap().session_id = Some(session_id.to_owned());
        self.write_state(Some(old), current)
    }
    fn retired(&mut self, operation: &SessionOperationId) -> Result<()> {
        if !operation.is_valid() {
            return Err(JournalError::InvalidInput);
        }
        self.reconcile()?;
        let old = self.state()?.ok_or(JournalError::ConflictingOperation)?;
        let name = receipt_name(operation);
        let Some(pending) = &old.pending else {
            return if self.receipt_at(&name)?.is_some() {
                self.sync_retained_file(&name)?;
                fs::fsync(&self.directory)?;
                Ok(())
            } else {
                Err(JournalError::ConflictingOperation)
            };
        };
        if pending.operation != *operation {
            return Err(JournalError::ConflictingOperation);
        }
        let receipt = RetirementReceipt {
            format: FORMAT.into(),
            uid: self.uid,
            retired: pending.clone(),
        };
        if let Some(existing) = self.receipt_at(&name)? {
            if existing != receipt {
                return Err(JournalError::ConflictingOperation);
            }
            self.sync_retained_file(&name)?;
            if let Some(staged) = self.receipt_at(RECEIPT_NEXT)? {
                if staged != receipt {
                    return Err(JournalError::ConflictingOperation);
                }
                fs::fsync(&self.directory)?;
                fs::unlinkat(&self.directory, RECEIPT_NEXT, AtFlags::empty())?;
            }
        } else {
            if let Some(existing) = self.receipt_at(RECEIPT_NEXT)? {
                if existing != receipt {
                    return Err(JournalError::ConflictingOperation);
                }
            } else {
                self.create(RECEIPT_NEXT, &receipt)?;
            }
            self.sync_retained_file(RECEIPT_NEXT)?;
            fs::renameat_with(
                &self.directory,
                RECEIPT_NEXT,
                &self.directory,
                &name,
                RenameFlags::NOREPLACE,
            )?;
        }
        fs::fsync(&self.directory).map_err(|_| JournalError::UncertainWrite)?;
        self.inject(FailPoint::AfterReceipt)?;
        let mut current = old.clone();
        current.pending = None;
        self.write_state(Some(old), current)
    }
    fn any_receipt(&self) -> Result<bool> {
        for entry in Dir::read_from(&self.directory)? {
            let entry = entry?;
            if entry.file_name().to_str().is_ok_and(receipt_name_valid) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn history(&self, after: Option<&str>, limit: usize) -> Result<HistoryPage> {
        // At most limit+1 names and limit bounded records in memory, regardless of history size.
        // Enumeration scans names only; no history payload is loaded outside the selected page.
        let mut names = BTreeSet::new();
        for entry in Dir::read_from(&self.directory)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if receipt_name_valid(&name) && after.is_none_or(|after| name.as_str() > after) {
                names.insert(name);
                if names.len() > limit + 1 {
                    names.pop_last();
                }
            }
        }
        let has_more = names.len() > limit;
        if has_more {
            names.pop_last();
        }
        let next_after = has_more.then(|| names.last().unwrap().clone());
        let mut records = Vec::with_capacity(names.len());
        for name in names {
            records.push(
                self.receipt_at(&name)?
                    .ok_or(JournalError::ForeignContent)?,
            );
        }
        Ok(HistoryPage {
            records,
            next_after,
        })
    }
    fn inject(&mut self, point: FailPoint) -> Result<()> {
        #[cfg(test)]
        if self.fail == Some(point) {
            self.fail = None;
            return Err(JournalError::UncertainWrite);
        }
        let _ = point;
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailPoint {
    AfterWriteBeforeFileSync,
    BeforeRecoveryFileSync,
    BeforeRename,
    AfterRename,
    AfterReceipt,
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
