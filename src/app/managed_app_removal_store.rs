//! One durable removal intent per account/application. No Provider RPCs live here.
//! Call all methods from owned, joined blocking work; Clone retains the same lock.
use centeral_sdk::{
    app_unregister::{
        AppRegistrationBinding, AppUnregisterClosureBasis, AppUnregisterOperationRecord,
        AppUnregisterOutcome, AppUnregisterRejection,
    },
    protocol::{SessionOperationId, validate_app_id},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_BYTES: usize = 256 * 1024;
const MAX_DISCOVERY_ENTRIES: usize = 8192;
const MAX_DISCOVERY_APPS: usize = 4096;
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub binding: AppRegistrationBinding,
    pub operation_id: SessionOperationId,
    /// Durable permission to dispatch, not proof the request was delivered.
    pub dispatch_requested: bool,
    pub terminal: Option<AppUnregisterOperationRecord>,
    pub retirement_requested: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetirementEvidence {
    Acknowledged,
    ObservedBarrier,
}
/// Local durable terminal decision plus an authenticated operation-retirement
/// barrier recorded by the controller. Neither Applied nor this receipt asserts
/// physical cleanup, remote completion, or a joined Provider/child process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalReceipt {
    pub intent: Intent,
    pub retirement: RetirementEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    account: String,
    app_id: String,
    namespace: String,
    next_sequence: u64,
    retired_through: u64,
    pending: Option<Intent>,
    last_terminal: Option<TerminalReceipt>,
}
impl State {
    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION
            || !AppRegistrationBinding::valid_account(&self.account)
            || !validate_app_id(&self.app_id)
            || !SessionOperationId::valid_namespace(&self.namespace)
            || self.next_sequence == 0
            || self.retired_through >= self.next_sequence
        {
            return Err("Invalid application-removal history identity".into());
        }
        if let Some(intent) = &self.pending {
            validate_intent(intent, self)?;
            if intent.operation_id.sequence != self.next_sequence - 1
                || self.retired_through.checked_add(1) != Some(intent.operation_id.sequence)
            {
                return Err("Application-removal history lost a pending sequence".into());
            }
        } else if self.retired_through != self.next_sequence - 1 {
            return Err("Application-removal history has an unresolved sequence gap".into());
        }
        match &self.last_terminal {
            Some(receipt) => {
                validate_intent(&receipt.intent, self)?;
                if receipt.intent.operation_id.sequence != self.retired_through
                    || !receipt.intent.retirement_requested
                    || receipt.intent.terminal.is_none()
                {
                    return Err("Invalid retained application-removal terminal receipt".into());
                }
            }
            None if self.retired_through != 0 => {
                return Err("Retirement has no retained terminal decision".into());
            }
            None => {}
        }
        Ok(())
    }
}
fn validate_intent(intent: &Intent, state: &State) -> Result<(), String> {
    intent
        .binding
        .validate_for(&state.app_id)
        .map_err(|error| error.to_string())?;
    if intent.binding.account_public_key != state.account
        || !intent.operation_id.is_valid()
        || intent.operation_id.namespace != state.namespace
    {
        return Err("Application-removal intent changed account or operation namespace".into());
    }
    if let Some(record) = &intent.terminal {
        validate_record(record, intent)?;
    }
    if intent.retirement_requested && intent.terminal.is_none() {
        return Err("Retirement requires a durable terminal decision".into());
    }
    Ok(())
}
fn validate_record(record: &AppUnregisterOperationRecord, intent: &Intent) -> Result<(), String> {
    if record.operation_id != intent.operation_id
        || record.expected != intent.binding
        || !lower_hex(&record.decision_provider_instance, 32)
    {
        return Err(
            "Removal receipt does not match the exact saved operation and registration".into(),
        );
    }
    if matches!(record.outcome, AppUnregisterOutcome::Applied)
        && record.decision_provider_instance != intent.binding.provider_instance
    {
        return Err("Applied removal was not decided by the original Provider".into());
    }
    if let Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
        provider_instance,
        retirement_id,
    }) = &record.closure_basis
        && (provider_instance != &intent.binding.provider_instance || *retirement_id == 0)
    {
        return Err("Removal closure basis does not name the original Provider".into());
    }
    Ok(())
}
fn receipt_follows(old: &AppUnregisterOperationRecord, new: &AppUnregisterOperationRecord) -> bool {
    let mut expected = old.clone();
    expected.closure_basis = new.closure_basis.clone();
    expected == *new
        && old
            .closure_basis
            .as_ref()
            .is_none_or(|basis| new.closure_basis.as_ref() == Some(basis))
}
fn successor(old: &State, new: &State) -> Result<(), String> {
    old.validate()?;
    new.validate()?;
    if old.version != new.version
        || old.account != new.account
        || old.app_id != new.app_id
        || old.namespace != new.namespace
    {
        return Err("Removal recovery cannot replace its durable scope".into());
    }
    let valid = match (&old.pending, &new.pending) {
        (None, None) => old == new,
        (None, Some(intent)) => {
            old.next_sequence.checked_add(1) == Some(new.next_sequence)
                && intent.operation_id.sequence == old.next_sequence
                && !intent.dispatch_requested
                && intent.terminal.is_none()
                && !intent.retirement_requested
                && old.retired_through == new.retired_through
                && old.last_terminal == new.last_terminal
        }
        (Some(before), Some(after)) => {
            before.binding == after.binding
                && before.operation_id == after.operation_id
                && (!before.dispatch_requested || after.dispatch_requested)
                && (!before.retirement_requested || after.retirement_requested)
                && before.terminal.as_ref().is_none_or(|record| {
                    after
                        .terminal
                        .as_ref()
                        .is_some_and(|new| receipt_follows(record, new))
                })
                && old.next_sequence == new.next_sequence
                && old.retired_through == new.retired_through
                && old.last_terminal == new.last_terminal
        }
        (Some(intent), None) => {
            new.next_sequence == old.next_sequence
                && new.retired_through == intent.operation_id.sequence
                && new
                    .last_terminal
                    .as_ref()
                    .is_some_and(|receipt| receipt.intent == *intent)
        }
    };
    if valid {
        Ok(())
    } else {
        Err("Removal recovery would replace or discard unresolved work".into())
    }
}
struct Inner {
    directory: PathBuf,
    _lock: File,
    state: State,
    uncertain: bool,
}
impl Inner {
    fn ready(&self) -> Result<(), String> {
        if self.uncertain {
            Err("Removal history has an uncertain write; reconcile it before continuing".into())
        } else {
            Ok(())
        }
    }
    fn commit(&mut self, next: State) -> Result<(), String> {
        self.ready()?;
        successor(&self.state, &next)?;
        encoded(&next)?;
        self.uncertain = true;
        persist(&self.directory, &next)?;
        self.state = next;
        self.uncertain = false;
        Ok(())
    }
}
#[derive(Clone)]
pub struct Store(Arc<Mutex<Inner>>);
impl std::fmt::Debug for Store {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AppRemovalStore { owner: <retained> }")
    }
}
impl Store {
    /// Read-only discovery, never removal authorization. The controller must
    /// open each exact Store, acquire its lock, and reconcile before any RPC.
    /// A partially written or conflicting document is an error, not an empty queue.
    pub fn pending_app_ids(config_dir: &Path, account: &str) -> Result<Vec<String>, String> {
        if !AppRegistrationBinding::valid_account(account) {
            return Err("Invalid application-removal account".into());
        }
        if !directory_present(config_dir)? {
            return Ok(Vec::new());
        }
        let parent = config_dir.join("managed-app-removals");
        if !directory_present(&parent)? {
            return Ok(Vec::new());
        }
        let account_dir = parent.join(account);
        if !directory_present(&account_dir)? {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        let mut app_count = 0usize;
        for (entry_count, entry) in std::fs::read_dir(&account_dir)
            .map_err(describe)?
            .enumerate()
        {
            if entry_count >= MAX_DISCOVERY_ENTRIES {
                return Err("Saved removal discovery exceeds its bounded directory scan; no empty queue was inferred".into());
            }
            let entry = entry.map_err(describe)?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| lower_hex(name, 64)) else {
                continue;
            };
            app_count += 1;
            if app_count > MAX_DISCOVERY_APPS {
                return Err("Saved removal discovery exceeds its bounded application scan; pending work remains retained".into());
            }
            let directory = entry.path();
            ordinary_directory(&directory)?;
            let main = directory.join("state.json");
            let next = directory.join("state.next");
            regular_or_absent(&main)?;
            regular_or_absent(&next)?;
            let previous = main.exists().then(|| read_state(&main)).transpose()?;
            let interrupted = next.exists().then(|| read_state(&next)).transpose()?;
            for state in [previous.as_ref(), interrupted.as_ref()]
                .into_iter()
                .flatten()
            {
                if state.account != account || app_component(&state.app_id) != name {
                    return Err("Saved removal history does not match its account and application directory".into());
                }
            }
            if let Some(interrupted) = &interrupted {
                if let Some(previous) = &previous {
                    successor(previous, interrupted)?;
                } else if interrupted.next_sequence != 1
                    || interrupted.pending.is_some()
                    || interrupted.last_terminal.is_some()
                {
                    return Err(
                        "Removal discovery found interrupted work without its committed state"
                            .into(),
                    );
                }
            }
            let current = interrupted
                .as_ref()
                .or(previous.as_ref())
                .ok_or("Existing removal directory has no verifiable state")?;
            // Include an interrupted pending->retired transition too. Store::open
            // must seal it and return its terminal receipt before the UI proceeds.
            if previous
                .as_ref()
                .is_some_and(|state| state.pending.is_some())
                || interrupted
                    .as_ref()
                    .is_some_and(|state| state.pending.is_some())
            {
                ids.push(current.app_id.clone());
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
    pub fn open(config_dir: PathBuf, account: String, app_id: String) -> Result<Self, String> {
        if !AppRegistrationBinding::valid_account(&account) || !validate_app_id(&app_id) {
            return Err("Invalid application-removal scope".into());
        }
        ordinary_directory(&config_dir)?;
        let parent = config_dir.join("managed-app-removals");
        create_directory(&parent)?;
        let account_dir = parent.join(&account);
        create_directory(&account_dir)?;
        // App IDs need not be path components. The exact unmodified ID is still
        // stored and checked in the document; this hash is only a bounded filename.
        let directory = account_dir.join(app_component(&app_id));
        let created = create_directory(&directory)?;
        let lock_path = directory.join("owner.lock");
        regular_or_absent(&lock_path)?;
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(&lock_path).map_err(describe)?;
        if lock.metadata().map_err(describe)?.len() != 0 {
            return Err("Removal owner lock contains unexpected data".into());
        }
        lock.try_lock().map_err(|_| {
            "This application removal is already owned by another window".to_owned()
        })?;
        let state = match load(&directory, &account, &app_id, None)? {
            Some(state) => state,
            None if created => {
                let state = State {
                    version: VERSION,
                    account,
                    app_id,
                    namespace: hex::encode(rand::random::<[u8; 16]>()),
                    next_sequence: 1,
                    retired_through: 0,
                    pending: None,
                    last_terminal: None,
                };
                persist(&directory, &state)?;
                state
            }
            None => {
                return Err(
                    "Existing removal history has no state; its namespace was not replaced".into(),
                );
            }
        };
        Ok(Self(Arc::new(Mutex::new(Inner {
            directory,
            _lock: lock,
            state,
            uncertain: false,
        }))))
    }
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, String> {
        self.0
            .lock()
            .map_err(|_| "Removal owner failed; retain its unresolved history".into())
    }
    pub fn reconcile(&self) -> Result<(), String> {
        let mut owner = self.lock()?;
        owner.uncertain = true;
        let state = load(
            &owner.directory,
            &owner.state.account,
            &owner.state.app_id,
            Some(&owner.state),
        )?
        .ok_or("Removal history disappeared while owned")?;
        owner.state = state;
        owner.uncertain = false;
        Ok(())
    }
    pub fn pending(&self) -> Result<Option<Intent>, String> {
        let owner = self.lock()?;
        owner.ready()?;
        Ok(owner.state.pending.clone())
    }
    pub fn last_terminal(&self) -> Result<Option<TerminalReceipt>, String> {
        let owner = self.lock()?;
        owner.ready()?;
        Ok(owner.state.last_terminal.clone())
    }
    pub fn allocate(&self, binding: AppRegistrationBinding) -> Result<Intent, String> {
        let mut owner = self.lock()?;
        owner.ready()?;
        if owner.state.pending.is_some() {
            return Err("Resolve the existing removal operation before allocating another".into());
        }
        let next_sequence = owner
            .state
            .next_sequence
            .checked_add(1)
            .ok_or("Removal operation sequence exhausted")?;
        let intent = Intent {
            binding,
            operation_id: SessionOperationId {
                namespace: owner.state.namespace.clone(),
                sequence: owner.state.next_sequence,
            },
            dispatch_requested: false,
            terminal: None,
            retirement_requested: false,
        };
        let mut next = owner.state.clone();
        next.pending = Some(intent.clone());
        next.next_sequence = next_sequence;
        next.validate()?;
        terminal_capacity(&next)?;
        owner.commit(next)?;
        Ok(intent)
    }
    fn update_intent(
        &self,
        operation: &SessionOperationId,
        update: impl FnOnce(&mut Intent) -> Result<(), String>,
    ) -> Result<Intent, String> {
        let mut owner = self.lock()?;
        owner.ready()?;
        let mut next = owner.state.clone();
        let intent = next
            .pending
            .as_mut()
            .filter(|intent| intent.operation_id == *operation)
            .ok_or("The exact removal operation is not pending")?;
        update(intent)?;
        let result = intent.clone();
        if next == owner.state {
            return Ok(result);
        }
        owner.commit(next)?;
        Ok(result)
    }
    pub fn mark_dispatch_requested(
        &self,
        operation: &SessionOperationId,
    ) -> Result<Intent, String> {
        // Recheck prospective terminal size before allowing destructive dispatch.
        {
            let owner = self.lock()?;
            owner.ready()?;
            terminal_capacity(&owner.state)?;
        }
        self.update_intent(operation, |intent| {
            if intent.terminal.is_some() {
                return Err("A terminal removal decision cannot be dispatched again".into());
            }
            intent.dispatch_requested = true;
            Ok(())
        })
    }
    pub fn record_terminal(&self, record: AppUnregisterOperationRecord) -> Result<Intent, String> {
        let operation = record.operation_id.clone();
        self.update_intent(&operation, |intent| {
            validate_record(&record, intent)?;
            if intent
                .terminal
                .as_ref()
                .is_some_and(|old| !receipt_follows(old, &record))
            {
                return Err("Removal response changed the saved terminal decision".into());
            }
            intent.terminal = Some(record);
            Ok(())
        })
    }
    pub fn mark_retirement_requested(
        &self,
        operation: &SessionOperationId,
    ) -> Result<Intent, String> {
        self.update_intent(operation, |intent| {
            if intent.terminal.is_none() {
                return Err("Record the exact terminal decision before retirement".into());
            }
            intent.retirement_requested = true;
            Ok(())
        })
    }
    pub fn finish_retired(
        &self,
        operation: &SessionOperationId,
        retirement: RetirementEvidence,
    ) -> Result<TerminalReceipt, String> {
        let mut owner = self.lock()?;
        owner.ready()?;
        if let Some(receipt) = &owner.state.last_terminal
            && receipt.intent.operation_id == *operation
        {
            return Ok(receipt.clone());
        }
        let intent = owner
            .state
            .pending
            .as_ref()
            .filter(|intent| intent.operation_id == *operation)
            .ok_or("The exact removal operation is not pending")?;
        if !intent.retirement_requested || intent.terminal.is_none() {
            return Err("Retirement has no durable terminal decision and dispatch intent".into());
        }
        let receipt = TerminalReceipt {
            intent: intent.clone(),
            retirement,
        };
        let mut next = owner.state.clone();
        next.pending = None;
        next.retired_through = operation.sequence;
        next.last_terminal = Some(receipt.clone());
        owner.commit(next)?;
        Ok(receipt)
    }
}
fn terminal_capacity(state: &State) -> Result<(), String> {
    let mut prospective = state.clone();
    if let Some(intent) = &mut prospective.pending
        && intent.terminal.is_none()
    {
        intent.terminal = Some(AppUnregisterOperationRecord {
            operation_id: intent.operation_id.clone(),
            expected: intent.binding.clone(),
            decision_provider_instance: intent.binding.provider_instance.clone(),
            outcome: AppUnregisterOutcome::Rejected {
                reason: AppUnregisterRejection::ResourceDeletionLimit,
            },
            closure_basis: Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
                provider_instance: intent.binding.provider_instance.clone(),
                retirement_id: u64::MAX,
            }),
        });
    }
    encoded(&prospective).map(|_| ())
}
fn lower_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
fn app_component(app_id: &str) -> String {
    hex::encode(Sha256::digest(app_id.as_bytes()))
}
fn directory_present(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err("Removal history requires an ordinary directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(describe(error)),
    }
}
fn encoded(state: &State) -> Result<Vec<u8>, String> {
    state.validate()?;
    let bytes = serde_json::to_vec(state).map_err(describe)?;
    if bytes.len() > MAX_BYTES {
        Err("Removal history exceeds its bounded size; dispatch was not authorized".into())
    } else {
        Ok(bytes)
    }
}
fn read_state(path: &Path) -> Result<State, String> {
    regular_or_absent(path)?;
    let file = File::open(path).map_err(describe)?;
    if file.metadata().map_err(describe)?.len() > MAX_BYTES as u64 {
        return Err("Removal history exceeds its bounded size".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(describe)?;
    if bytes.len() > MAX_BYTES {
        return Err("Removal history exceeds its bounded size".into());
    }
    let state: State = serde_json::from_slice(&bytes)
        .map_err(|_| "Incomplete or invalid removal history was preserved".to_owned())?;
    state.validate()?;
    Ok(state)
}
fn load(
    directory: &Path,
    account: &str,
    app_id: &str,
    baseline: Option<&State>,
) -> Result<Option<State>, String> {
    let path = directory.join("state.json");
    let temporary = directory.join("state.next");
    regular_or_absent(&path)?;
    regular_or_absent(&temporary)?;
    let previous = path.exists().then(|| read_state(&path)).transpose()?;
    let pending = temporary
        .exists()
        .then(|| read_state(&temporary))
        .transpose()?;
    for state in [previous.as_ref(), pending.as_ref()].into_iter().flatten() {
        if state.account != account || state.app_id != app_id {
            return Err("Removal history belongs to another account or application".into());
        }
    }
    let chosen = if let Some(next) = pending {
        if let Some(previous) = &previous {
            successor(previous, &next)?;
        } else if next.next_sequence != 1 || next.pending.is_some() || next.last_terminal.is_some()
        {
            return Err(
                "Removal history lost its committed state; interrupted work was preserved".into(),
            );
        }
        if let Some(baseline) = baseline {
            successor(baseline, &next)?;
        }
        sync_owned_file(&temporary)?;
        publish_state(&temporary, &path)?;
        Some(next)
    } else {
        if let (Some(baseline), Some(previous)) = (baseline, previous.as_ref()) {
            successor(baseline, previous)?;
        }
        previous
    };
    if chosen.is_some() {
        sync_owned_file(&path)?;
        #[cfg(not(windows))]
        sync_directory(directory)?;
        // A previous Windows move may have completed before its caller lost
        // the result. Republishing the same validated state obtains a fresh
        // write-through success; mere path presence is not that evidence.
        #[cfg(windows)]
        if let Some(state) = &chosen {
            persist(directory, state)?;
        }
    }
    Ok(chosen)
}
fn persist(directory: &Path, state: &State) -> Result<(), String> {
    let bytes = encoded(state)?;
    let temporary = directory.join("state.next");
    let path = directory.join("state.json");
    regular_or_absent(&temporary)?;
    regular_or_absent(&path)?;
    if temporary.exists() {
        return Err("An interrupted removal write must be reconciled first".into());
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(describe)?;
    file.write_all(&bytes).map_err(describe)?;
    file.sync_all().map_err(describe)?;
    drop(file);
    publish_state(&temporary, &path)?;
    #[cfg(not(windows))]
    sync_directory(directory)?;
    Ok(())
}
fn sync_owned_file(path: &Path) -> Result<(), String> {
    regular_or_absent(path)?;
    // FlushFileBuffers requires write access. No create/truncate is permitted
    // while reconciling a previously saved record.
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.write(true);
    let file = options.open(path).map_err(describe)?;
    file.sync_all().map_err(describe)
}
#[cfg(windows)]
fn publish_state(temporary: &Path, path: &Path) -> Result<(), String> {
    if temporary.parent() != path.parent() {
        return Err("Removal publication requires the same directory".into());
    }
    // atomicwrites 0.4.4 uses MoveFileExW with WRITE_THROUGH and
    // REPLACE_EXISTING, without COPY_ALLOWED. File data is flushed first and
    // both handles are closed. A failed move leaves reconciliation in charge.
    atomicwrites::replace_atomic(temporary, path).map_err(describe)
}
#[cfg(not(windows))]
fn publish_state(temporary: &Path, path: &Path) -> Result<(), String> {
    std::fs::rename(temporary, path).map_err(describe)
}
fn regular_or_absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(value) if value.is_file() => Ok(()),
        Ok(_) => Err("Removal history contains a non-regular file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(describe(error)),
    }
}
fn ordinary_directory(path: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(path).map_err(describe)?.is_dir() {
        Ok(())
    } else {
        Err("Removal history requires an ordinary directory".into())
    }
}
fn create_directory(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(value) if value.is_dir() => return Ok(false),
        Ok(_) => return Err("Removal history requires an ordinary directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(describe(error)),
    }
    let parent = path
        .parent()
        .ok_or("Removal history directory has no parent")?;
    ordinary_directory(parent)?;
    #[cfg(windows)]
    {
        // Publish only a newly created, empty sibling. Existing live directories
        // are never renamed. MoveFileExW WRITE_THROUGH also supports directories.
        let temporary = parent.join(format!(
            ".centeral-removal-directory-{}",
            hex::encode(rand::random::<[u8; 16]>())
        ));
        std::fs::create_dir(&temporary).map_err(describe)?;
        atomicwrites::move_atomic(&temporary, path).map_err(|error| {
            format!(
                "Removal directory publication failed: {error}; its empty staging directory was retained at {}",
                temporary.display()
            )
        })?;
    }
    #[cfg(not(windows))]
    {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path).map_err(describe)?;
        sync_directory(parent)?;
    }
    Ok(true)
}
#[cfg(not(windows))]
fn sync_directory(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(describe)
}
fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
