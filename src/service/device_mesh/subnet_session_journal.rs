//! Original subnet session intents under the held mesh Store. Restoring never resumes work.
use super::super::caller::subnet_owner::packets::{SessionTerms, registration};
use super::{Store, fs, read, sync_file, text, validate_file};
use centeral_sdk::protocol::{AppRecord, SessionOperationId};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(test, any(target_os = "linux", target_os = "android")))]
use std::{fs::File, io::Write};
const STATE: &str = "subnet-sessions.json";
const NEXT: &str = "subnet-sessions.next";
const LIMIT: usize = 262_144;
const MAX_RECORDS: usize = 128;
type Result<T> = std::result::Result<T, String>;

pub(super) struct Expected {
    bytes: Vec<u8>,
    identity: Option<(u64, u64)>,
}
fn file_identity(directory: &rustix::fd::OwnedFd, name: &str) -> Result<(u64, u64)> {
    let fd = fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(text)?;
    validate_file(&fd)?;
    let value = fs::fstat(&fd).map_err(text)?;
    Ok((value.st_dev, value.st_ino))
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Context {
    pub provider: String,
    pub epoch: u64,
    pub generation: u64,
    pub book_revision: u64,
    pub checkpoint_revision: u64,
    pub registration: AppRecord,
    pub terms: SessionTerms,
    pub consumer: bool,
}
impl Context {
    pub fn remote(&self) -> [u8; 32] {
        if self.consumer {
            self.terms.router
        } else {
            self.terms.consumer
        }
    }
    fn validate(&self, account: [u8; 32], local: [u8; 32]) -> Result<()> {
        // Structural decoding preserves expired/revoked operation evidence. Current
        // policy, proof and underlay checks remain the live owner's responsibility.
        self.terms.validate(&[])?;
        if self.terms.account != account
            || self.provider.len() != 32
            || !self
                .provider
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.generation == 0
            || self.book_revision == 0
            || self.checkpoint_revision == 0
            || (if self.consumer {
                self.terms.consumer
            } else {
                self.terms.router
            }) != local
            || self.registration != registration()
        {
            return Err("Original subnet session context differs".into());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Intent {
    pub context: Context,
    pub operation: SessionOperationId,
    pub entered: bool,
    pub session: Option<String>,
    pub native_entered: bool,
    pub native_joined: bool,
    pub terminal: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Journal {
    version: u8,
    account: [u8; 32],
    local: [u8; 32],
    namespace: String,
    sequence: u64,
    retired: u64,
    records: BTreeMap<u64, Intent>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    previous: Option<[u8; 32]>,
    journal: Journal,
}
impl Journal {
    #[cfg(any(test, any(target_os = "linux", target_os = "android")))]
    pub fn new(account: [u8; 32], local: [u8; 32]) -> Self {
        Self {
            version: 1,
            account,
            local,
            namespace: hex::encode(rand::random::<[u8; 16]>()),
            sequence: 0,
            retired: 0,
            records: BTreeMap::new(),
        }
    }
    fn initial(&self) -> bool {
        self.sequence == 0 && self.retired == 0 && self.records.is_empty()
    }
    pub fn records(&self) -> impl Iterator<Item = &Intent> {
        self.records.values()
    }
    #[cfg(any(test, any(target_os = "linux", target_os = "android")))]
    pub fn is_retired(&self, operation: &SessionOperationId) -> bool {
        operation.is_valid()
            && operation.namespace == self.namespace
            && operation.sequence <= self.retired
    }
    fn validate(&self, account: [u8; 32], local: [u8; 32]) -> Result<()> {
        if self.version != 1
            || self.account != account
            || self.local != local
            || account == [0; 32]
            || local == [0; 32]
            || !SessionOperationId::valid_namespace(&self.namespace)
            || self.retired > self.sequence
            || self.records.len() > MAX_RECORDS
            || self.sequence.checked_sub(self.retired) != Some(self.records.len() as u64)
        {
            return Err("Subnet session journal identity or bounds differ".into());
        }
        let mut peers = BTreeSet::new();
        for (sequence, intent) in &self.records {
            intent.context.validate(account, local)?;
            if *sequence <= self.retired
                || *sequence > self.sequence
                || intent.operation.sequence != *sequence
                || intent.operation.namespace != self.namespace
                || !intent.operation.is_valid()
                || intent.session.as_ref().is_some_and(|id| {
                    !intent.entered
                        || id.is_empty()
                        || id.len() > 256
                        || id.chars().any(char::is_control)
                })
                || (intent.native_entered && (!intent.entered || intent.session.is_none()))
                || (intent.native_joined && !intent.native_entered)
                || (intent.terminal && intent.native_entered && !intent.native_joined)
                || (!intent.terminal && !peers.insert(intent.context.remote()))
            {
                return Err("Subnet session journal operation identity differs".into());
            }
        }
        Ok(())
    }
    pub fn allocate(&mut self, context: Context) -> Result<Intent> {
        context.validate(self.account, self.local)?;
        if self.records.len() >= MAX_RECORDS
            || self
                .records
                .values()
                .any(|r| r.context.remote() == context.remote())
        {
            return Err("Original subnet operation remains retained or journal is full".into());
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("Subnet operation sequence exhausted")?;
        let intent = Intent {
            context,
            operation: SessionOperationId {
                namespace: self.namespace.clone(),
                sequence,
            },
            entered: false,
            session: None,
            native_entered: false,
            native_joined: false,
            terminal: false,
        };
        self.records.insert(sequence, intent.clone());
        self.sequence = sequence;
        self.validate(self.account, self.local)?;
        Ok(intent)
    }
    fn record_mut(&mut self, original: &Intent) -> Result<&mut Intent> {
        let record = self
            .records
            .get_mut(&original.operation.sequence)
            .ok_or("Original subnet intent absent")?;
        if record != original {
            return Err("Original subnet intent changed".into());
        }
        Ok(record)
    }
    pub fn enter(&mut self, original: &Intent) -> Result<Intent> {
        let r = self.record_mut(original)?;
        if r.entered || r.terminal {
            return Err("Original subnet mutation already entered or retired".into());
        }
        r.entered = true;
        Ok(r.clone())
    }
    pub fn bind_session(&mut self, original: &Intent, id: String) -> Result<Intent> {
        if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
            return Err("Invalid original subnet session identity".into());
        }
        let r = self.record_mut(original)?;
        if !r.entered || r.session.is_some() || r.terminal {
            return Err("Original subnet session cannot be replaced".into());
        }
        r.session = Some(id);
        Ok(r.clone())
    }
    /// Durable before the original helper owner can enter any native work.
    pub fn mark_native_entered(&mut self, original: &Intent) -> Result<Intent> {
        let r = self.record_mut(original)?;
        if !r.entered || r.session.is_none() || r.native_entered || r.terminal {
            return Err("Original native subnet entry cannot be repeated or guessed".into());
        }
        r.native_entered = true;
        Ok(r.clone())
    }
    /// Requires original native closure evidence; decoding or process absence
    /// cannot call this to turn a lost helper into successful cleanup.
    pub fn mark_native_joined(&mut self, original: &Intent) -> Result<Intent> {
        let r = self.record_mut(original)?;
        if !r.native_entered || r.native_joined || r.terminal {
            return Err("Original native subnet closure cannot be replaced".into());
        }
        r.native_joined = true;
        Ok(r.clone())
    }
    /// Only the retained coordinator calls this after original session/native/drain closure.
    pub fn mark_terminal(&mut self, original: &Intent) -> Result<Intent> {
        let r = self.record_mut(original)?;
        if r.native_entered && !r.native_joined {
            return Err("Original native subnet cleanup remains unresolved".into());
        }
        r.terminal = true;
        Ok(r.clone())
    }
    #[cfg(any(test, any(target_os = "linux", target_os = "android")))]
    pub fn retirement_prefix(&self) -> Option<(String, u64)> {
        let through = self
            .records
            .iter()
            .find(|(_, r)| !r.terminal)
            .map_or(self.sequence, |(n, _)| n - 1);
        (through > self.retired).then(|| (self.namespace.clone(), through))
    }
    pub fn acknowledge_retirement(&mut self, through: u64) -> Result<()> {
        if through < self.retired
            || through > self.sequence
            || self.records.range(..=through).any(|(_, r)| !r.terminal)
        {
            return Err("Subnet operation retirement exceeds proven terminal prefix".into());
        }
        self.records.retain(|n, _| *n > through);
        self.retired = through;
        Ok(())
    }
    fn follows(&self, old: &Self) -> bool {
        if self.account != old.account
            || self.local != old.local
            || self.namespace != old.namespace
            || self.version != old.version
        {
            return false;
        }
        if self == old {
            return true;
        }
        if self.retired > old.retired {
            let mut expected = old.clone();
            return expected.acknowledge_retirement(self.retired).is_ok() && &expected == self;
        }
        if self.sequence == old.sequence.saturating_add(1) && self.sequence > old.sequence {
            let Some(added) = self.records.get(&self.sequence) else {
                return false;
            };
            let mut expected = old.clone();
            return expected
                .allocate(added.context.clone())
                .is_ok_and(|intent| intent == *added)
                && &expected == self;
        }
        if self.sequence != old.sequence
            || self.retired != old.retired
            || self.records.len() != old.records.len()
        {
            return false;
        }
        let mut changed = self
            .records
            .iter()
            .filter(|(n, value)| old.records.get(n) != Some(*value));
        let Some((n, next)) = changed.next() else {
            return false;
        };
        if changed.next().is_some() {
            return false;
        }
        let Some(previous) = old.records.get(n) else {
            return false;
        };
        let mut expected = old.clone();
        let changed = if !previous.entered && next.entered {
            expected.enter(previous)
        } else if previous.session.is_none()
            && let Some(session) = &next.session
        {
            expected.bind_session(previous, session.clone())
        } else if !previous.native_entered && next.native_entered {
            expected.mark_native_entered(previous)
        } else if !previous.native_joined && next.native_joined {
            expected.mark_native_joined(previous)
        } else if !previous.terminal && next.terminal {
            expected.mark_terminal(previous)
        } else {
            return false;
        };
        changed.is_ok() && &expected == self
    }
}

impl Store {
    pub(in crate::service::device_mesh) fn release_after_subnet_sessions(
        &mut self,
        local: [u8; 32],
    ) -> Result<()> {
        if self.released {
            return Ok(());
        }
        if self
            .subnet_sessions(local)?
            .as_ref()
            .is_some_and(|journal| journal.records().next().is_some())
        {
            return Err("Original subnet operation cleanup remains retained".into());
        }
        self.release()
    }
    pub(in crate::service::device_mesh) fn subnet_sessions(
        &self,
        local: [u8; 32],
    ) -> Result<Option<Journal>> {
        self.check_named()?;
        if self.subnet_sessions_pending || read(&self.directory, NEXT)?.is_some() {
            return Err("Original subnet session publication requires recovery".into());
        }
        read(&self.directory, STATE)?
            .map(|bytes| {
                self.decode_subnet_sessions(&bytes, local)
                    .map(|(_, journal)| journal)
            })
            .transpose()
    }
    fn decode_subnet_sessions(&self, bytes: &[u8], local: [u8; 32]) -> Result<(Staged, Journal)> {
        if bytes.len() > LIMIT {
            return Err("Subnet session journal exceeds bound".into());
        }
        let stage: Staged = serde_json::from_slice(bytes).map_err(text)?;
        stage.journal.validate(self.account, local)?;
        let journal = stage.journal.clone();
        Ok((stage, journal))
    }
    #[cfg(any(test, any(target_os = "linux", target_os = "android")))]
    pub(in crate::service::device_mesh) fn initialize_subnet_sessions(
        &mut self,
        local: [u8; 32],
    ) -> Result<Journal> {
        if let Some(saved) = self.subnet_sessions(local)? {
            return Ok(saved);
        }
        let empty = Journal::new(self.account, local);
        self.save_subnet_sessions(local, None, &empty)?;
        Ok(empty)
    }
    /// The original coordinator records intent before entering any session mutation.
    /// Finite synchronous I/O cannot detach a writer at an await boundary.
    #[cfg(any(test, any(target_os = "linux", target_os = "android")))]
    pub(in crate::service::device_mesh) fn save_subnet_sessions(
        &mut self,
        local: [u8; 32],
        expected: Option<&Journal>,
        next: &Journal,
    ) -> Result<()> {
        self.check_named()?;
        next.validate(self.account, local)?;
        if self.subnet_sessions_pending {
            return Err("original subnet publication requires recovery".into());
        }
        let old = read(&self.directory, STATE)?;
        let decoded = old
            .as_ref()
            .map(|bytes| {
                self.decode_subnet_sessions(bytes, local)
                    .map(|(_, checkpoint)| checkpoint)
            })
            .transpose()?;
        if decoded.as_ref() != expected {
            return Err("subnet checkpoint changed outside its retained writer".into());
        }
        if read(&self.directory, NEXT)?.is_some() {
            return Err("subnet staged checkpoint already exists".into());
        }
        if decoded.as_ref() == Some(next) {
            self.subnet_sessions_expected = Some(Expected {
                bytes: old.clone().ok_or("Existing subnet bytes absent")?,
                identity: Some(file_identity(&self.directory, STATE)?),
            });
            self.subnet_sessions_pending = true;
            return self.recover_subnet_sessions(local);
        }
        if expected.is_some_and(|old| !next.follows(old)) || (expected.is_none() && !next.initial())
        {
            return Err("subnet checkpoint is not an exact monotonic successor".into());
        }
        let stage = Staged {
            previous: old.as_ref().map(|bytes| Sha256::digest(bytes).into()),
            journal: next.clone(),
        };
        let bytes = serde_json::to_vec(&stage).map_err(text)?;
        if bytes.len() > LIMIT {
            return Err("subnet stage exceeds bound".into());
        }
        self.subnet_sessions_pending = true;
        self.subnet_sessions_expected = Some(Expected {
            bytes: bytes.clone(),
            identity: None,
        });
        let fd = fs::openat(
            &self.directory,
            NEXT,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(text)?;
        validate_file(&fd)?;
        let stat = fs::fstat(&fd).map_err(text)?;
        self.subnet_sessions_expected
            .as_mut()
            .ok_or("Subnet write identity absent")?
            .identity = Some((stat.st_dev, stat.st_ino));
        let mut file = File::from(fd);
        file.write_all(&bytes).map_err(text)?;
        file.sync_all().map_err(text)?;
        fs::fsync(&self.directory).map_err(text)?;
        self.recover_subnet_sessions(local)
    }
    pub(in crate::service::device_mesh) fn recover_subnet_sessions(
        &mut self,
        local: [u8; 32],
    ) -> Result<()> {
        self.check_named()?;
        if !self.subnet_sessions_pending
            && self.subnet_sessions_expected.is_none()
            && read(&self.directory, NEXT)?.is_none()
            && read(&self.directory, STATE)?.is_none()
        {
            return Ok(());
        }
        self.subnet_sessions_pending = true;
        if let Some(bytes) = read(&self.directory, NEXT)? {
            self.check_subnet_sessions_expected(NEXT, &bytes)?;
            let (stage, next) = self.decode_subnet_sessions(&bytes, local)?;
            let current = read(&self.directory, STATE)?;
            if stage.previous != current.as_ref().map(|bytes| Sha256::digest(bytes).into()) {
                return Err("subnet checkpoint predecessor differs; evidence retained".into());
            }
            if let Some(bytes) = &current {
                let (_, old) = self.decode_subnet_sessions(bytes, local)?;
                if !next.follows(&old) {
                    return Err("subnet staged transition is not monotonic".into());
                }
            } else if !next.initial() {
                return Err("initial subnet stage contains unexplained state".into());
            }
            if self.subnet_sessions_expected.is_none() {
                self.subnet_sessions_expected = Some(Expected {
                    bytes: bytes.clone(),
                    identity: Some(file_identity(&self.directory, NEXT)?),
                });
            }
            sync_file(&self.directory, NEXT)?;
            fs::fsync(&self.directory).map_err(text)?;
            #[cfg(test)]
            self.inject(super::Fault::BeforeRename)?;
            if current.is_none() {
                fs::renameat_with(
                    &self.directory,
                    NEXT,
                    &self.directory,
                    STATE,
                    fs::RenameFlags::NOREPLACE,
                )
                .map_err(text)?;
            } else {
                fs::renameat(&self.directory, NEXT, &self.directory, STATE).map_err(text)?;
            }
            #[cfg(test)]
            self.inject(super::Fault::AfterRename)?;
        }
        let bytes = read(&self.directory, STATE)?
            .ok_or("Subnet recovery outcome is missing; evidence retained")?;
        self.check_subnet_sessions_expected(STATE, &bytes)?;
        self.decode_subnet_sessions(&bytes, local)?;
        if self.subnet_sessions_expected.is_none() {
            self.subnet_sessions_expected = Some(Expected {
                bytes: bytes.clone(),
                identity: Some(file_identity(&self.directory, STATE)?),
            });
        }
        sync_file(&self.directory, STATE)?;
        fs::fsync(&self.directory).map_err(text)?;
        fs::fsync(&self.root).map_err(text)?;
        self.check_named()?;
        let after =
            read(&self.directory, STATE)?.ok_or("Subnet outcome disappeared during recovery")?;
        self.check_subnet_sessions_expected(STATE, &after)?;
        self.subnet_sessions_pending = false;
        self.subnet_sessions_expected = None;
        Ok(())
    }
    fn check_subnet_sessions_expected(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if let Some(expected) = &self.subnet_sessions_expected
            && (expected.bytes != bytes
                || expected.identity.is_none()
                || expected.identity != Some(file_identity(&self.directory, name)?))
        {
            return Err("Original subnet write outcome changed; recovery remains pending".into());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "subnet_session_journal_tests.rs"]
mod tests;
