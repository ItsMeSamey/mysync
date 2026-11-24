//! Fixed caller journal under the existing held mesh directory and owner lock.
//! Saved intent is never permission to resume a session or launch a helper.
use super::{Store, fs, read, sync_file, text, validate_file};
use centeral_sdk::protocol::SessionOperationId;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Write};

const STATE: &str = "caller.json";
const NEXT: &str = "caller.next";
const LIMIT: usize = 262_144;
const MAX_RECORDS: usize = 128;
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Intent {
    pub device: [u8; 32],
    pub provider: String,
    pub revision: u64,
    pub mtu: u16,
    pub operation: SessionOperationId,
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
    pub fn validate(&self, account: [u8; 32], local: [u8; 32]) -> Result<()> {
        if self.version != 1
            || self.account != account
            || self.local != local
            || !SessionOperationId::valid_namespace(&self.namespace)
            || self.retired > self.sequence
            || self.records.len() > MAX_RECORDS
            || self.sequence.checked_sub(self.retired) != Some(self.records.len() as u64)
            || self.records.iter().any(|(sequence, record)| {
                *sequence <= self.retired
                    || *sequence > self.sequence
                    || record.operation.sequence != *sequence
                    || record.operation.namespace != self.namespace
                    || record.device == self.local
                    || record.device == [0; 32]
                    || record.provider.len() != 32
                    || !record
                        .provider
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    || record.revision == 0
                    || !(super::super::negotiation::MIN_MTU..=super::super::negotiation::MAX_MTU)
                        .contains(&record.mtu)
            })
        {
            return Err(
                "mesh caller journal identity or bounds differ; saved state retained".into(),
            );
        }
        let mut active = std::collections::BTreeSet::new();
        if self
            .records
            .values()
            .any(|r| !r.terminal && !active.insert(r.device))
        {
            return Err("mesh caller journal has duplicate active device intent".into());
        }
        Ok(())
    }
    fn follows(&self, old: &Self) -> bool {
        self.namespace == old.namespace
            && self.sequence >= old.sequence
            && self.retired >= old.retired
            && old.records.iter().all(|(sequence, original)| {
                if *sequence <= self.retired {
                    return original.terminal;
                }
                self.records.get(sequence).is_some_and(|current| {
                    let mut expected = original.clone();
                    expected.terminal = current.terminal;
                    current == &expected && (!original.terminal || current.terminal)
                })
            })
            && self
                .records
                .range((
                    std::ops::Bound::Excluded(old.sequence),
                    std::ops::Bound::Unbounded,
                ))
                .all(|(_, record)| !record.terminal)
    }
    pub fn records(&self) -> impl Iterator<Item = &Intent> {
        self.records.values()
    }
    pub fn allocate(
        &mut self,
        device: [u8; 32],
        provider: String,
        revision: u64,
        mtu: u16,
    ) -> Result<Intent> {
        if self.records.values().any(|record| record.device == device) {
            return Err("original mesh operation remains unresolved".into());
        }
        if self.records.len() >= MAX_RECORDS {
            return Err("mesh operation journal full; finish retained cleanup first".into());
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("mesh operation sequence exhausted")?;
        let intent = Intent {
            device,
            provider,
            revision,
            mtu,
            operation: SessionOperationId {
                namespace: self.namespace.clone(),
                sequence,
            },
            terminal: false,
        };
        self.sequence = sequence;
        self.records.insert(sequence, intent.clone());
        self.validate(self.account, self.local)?;
        Ok(intent)
    }
    pub fn mark_terminal(&mut self, intent: &Intent) -> Result<()> {
        let record = self
            .records
            .get_mut(&intent.operation.sequence)
            .ok_or("original mesh operation missing")?;
        if record.operation != intent.operation
            || record.device != intent.device
            || record.provider != intent.provider
        {
            return Err("mesh cleanup operation identity differs".into());
        }
        record.terminal = true;
        Ok(())
    }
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
            return Err("mesh operation retirement exceeds proven terminal prefix".into());
        }
        self.records.retain(|sequence, _| *sequence > through);
        self.retired = through;
        Ok(())
    }
}

impl Store {
    pub(in crate::service::device_mesh) fn caller_journal(
        &self,
        local: [u8; 32],
    ) -> Result<Option<Journal>> {
        self.check_named()?;
        if self.caller_pending || read(&self.directory, NEXT)?.is_some() {
            return Err("mesh caller journal publication requires explicit recovery".into());
        }
        read(&self.directory, STATE)?
            .map(|bytes| self.decode_caller(&bytes, local))
            .transpose()
    }
    fn decode_caller(&self, bytes: &[u8], local: [u8; 32]) -> Result<Journal> {
        if bytes.len() > LIMIT {
            return Err("mesh caller journal exceeds bound".into());
        }
        let staged: Staged = serde_json::from_slice(bytes).map_err(text)?;
        staged.journal.validate(self.account, local)?;
        Ok(staged.journal)
    }
    /// No await between exclusive staging and the directory durability barrier.
    pub(in crate::service::device_mesh) fn save_caller(
        &mut self,
        local: [u8; 32],
        expected: Option<&Journal>,
        next: &Journal,
    ) -> Result<()> {
        self.check_named()?;
        next.validate(self.account, local)?;
        if self.caller_pending {
            return Err("Original caller publication requires recovery".into());
        }
        let old = read(&self.directory, STATE)?;
        let decoded = old
            .as_ref()
            .map(|b| self.decode_caller(b, local))
            .transpose()?;
        if decoded.as_ref() != expected {
            return Err("mesh caller journal changed outside its retained writer".into());
        }
        if read(&self.directory, NEXT)?.is_some() {
            return Err("mesh caller journal stage already exists".into());
        }
        if decoded.as_ref() == Some(next) {
            sync_file(&self.directory, STATE)?;
            return fs::fsync(&self.directory).map_err(text);
        }
        if expected.is_some_and(|old| !next.follows(old))
            || (expected.is_none() && next.retired != 0)
        {
            return Err(
                "Mesh caller history cannot reset, replace intent, or skip live work".into(),
            );
        }
        let stage = Staged {
            previous: old.as_ref().map(|b| Sha256::digest(b).into()),
            journal: next.clone(),
        };
        let bytes = serde_json::to_vec(&stage).map_err(text)?;
        if bytes.len() > LIMIT {
            return Err("mesh caller stage exceeds bound".into());
        }
        self.caller_pending = true;
        let fd = fs::openat(
            &self.directory,
            NEXT,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(text)?;
        validate_file(&fd)?;
        let mut file = File::from(fd);
        file.write_all(&bytes).map_err(text)?;
        file.sync_all().map_err(text)?;
        fs::fsync(&self.directory).map_err(text)?;
        self.recover_caller(local)
    }
    pub(in crate::service::device_mesh) fn recover_caller(
        &mut self,
        local: [u8; 32],
    ) -> Result<()> {
        self.check_named()?;
        if let Some(bytes) = read(&self.directory, NEXT)? {
            if bytes.len() > LIMIT {
                return Err("mesh caller stage exceeds bound".into());
            }
            let staged: Staged = serde_json::from_slice(&bytes).map_err(text)?;
            staged.journal.validate(self.account, local)?;
            let current = read(&self.directory, STATE)?;
            if staged.previous != current.as_ref().map(|b| Sha256::digest(b).into()) {
                return Err("mesh caller journal predecessor differs; evidence retained".into());
            }
            if let Some(current) = &current {
                let previous = self.decode_caller(current, local)?;
                if !staged.journal.follows(&previous) {
                    return Err("Mesh caller staged history is not a monotonic successor".into());
                }
            } else if staged.journal.retired != 0 {
                return Err("New mesh caller history contains an unexplained retirement".into());
            }
            // The complete envelope itself becomes the committed state. A failed
            // directory sync after rename leaves no NEXT; explicit recovery syncs
            // the exact committed bytes without allocating a replacement intent.
            sync_file(&self.directory, NEXT)?;
            fs::fsync(&self.directory).map_err(text)?;
            #[cfg(test)]
            self.inject(super::Fault::BeforeRename)?;
            fs::renameat(&self.directory, NEXT, &self.directory, STATE).map_err(text)?;
            #[cfg(test)]
            self.inject(super::Fault::AfterRename)?;
        }
        if let Some(bytes) = read(&self.directory, STATE)? {
            self.decode_caller(&bytes, local)?;
            sync_file(&self.directory, STATE)?;
        }
        fs::fsync(&self.directory).map_err(text)?;
        self.caller_pending = false;
        Ok(())
    }
}

#[cfg(test)]
#[path = "caller_journal_tests.rs"]
mod tests;
