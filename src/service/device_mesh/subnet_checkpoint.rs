//! Separate desired subnet checkpoint under the existing held mesh owner lock.
//! No live observation, selection, route or packet authority is serialized.
use super::super::caller::{subnet_advertisement::Publication, subnet_policy::Policy};
use super::{Store, fs, read, sync_file, text, validate_file};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Write};
const STATE: &str = "subnet.json";
const NEXT: &str = "subnet.next";
const LIMIT: usize = super::LIMIT as usize;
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
    let stat = fs::fstat(&fd).map_err(text)?;
    Ok((stat.st_dev, stat.st_ino))
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::service::device_mesh) struct Checkpoint {
    account: [u8; 32],
    local: [u8; 32],
    revision: u64,
    policy: Policy,
    publication: Option<Publication>,
    observations: BTreeMap<[u8; 32], Publication>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    account: [u8; 32],
    local: [u8; 32],
    revision: u64,
    policy: String,
    publication: Option<String>,
    observations: Vec<Observed>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observed {
    router: [u8; 32],
    publication: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    previous: Option<[u8; 32]>,
    checkpoint: Wire,
}
fn detail(error: impl std::fmt::Debug) -> String {
    format!("subnet checkpoint: {error:?}")
}
impl Checkpoint {
    fn empty(account: [u8; 32], local: [u8; 32]) -> Self {
        Self {
            account,
            local,
            revision: 1,
            policy: Policy::create(account),
            publication: None,
            observations: BTreeMap::new(),
        }
    }
    fn initial(&self) -> bool {
        self == &Self::empty(self.account, self.local)
    }
    pub(in crate::service::device_mesh) fn revision(&self) -> u64 {
        self.revision
    }
    pub(in crate::service::device_mesh) fn policy(&self) -> &Policy {
        &self.policy
    }
    pub(in crate::service::device_mesh) fn publication(&self) -> Option<&Publication> {
        self.publication.as_ref()
    }
    pub(in crate::service::device_mesh) fn observations(
        &self,
    ) -> impl Iterator<Item = (&[u8; 32], &Publication)> {
        self.observations.iter()
    }
    fn validate(&self, account: [u8; 32], local: [u8; 32]) -> Result<()> {
        if self.account != account
            || self.local != local
            || self.revision == 0
            || self.policy.account() != account
            || self.policy.revision() > self.revision
            || self
                .policy
                .grants()
                .any(|grant| grant.proposal.consumer() != local)
            || self.observations.len() > crate::service::MAX_ACCOUNT_DEVICES
        {
            return Err("subnet checkpoint identity, revision or bounds differ".into());
        }
        self.policy.encode().map_err(detail)?;
        if let Some(publication) = &self.publication {
            publication.encode().map_err(detail)?;
            if publication.revision() >= self.revision {
                return Err("local subnet publication is ahead of its checkpoint".into());
            }
        }
        for (router, publication) in &self.observations {
            if router == &local || router == &[0; 32] {
                return Err("invalid subnet observation router".into());
            }
            publication.encode().map_err(detail)?;
        }
        Ok(())
    }
    fn finish(mut self) -> Result<Self> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("subnet checkpoint revision exhausted")?;
        self.encode()?;
        Ok(self)
    }
    pub(in crate::service::device_mesh) fn with_policy(&self, next: Policy) -> Result<Self> {
        if next == self.policy {
            return Ok(self.clone());
        }
        if !next.follows(&self.policy) {
            return Err("subnet policy is not an exact successor".into());
        }
        let mut result = self.clone();
        result.policy = next;
        result.finish()
    }
    pub(in crate::service::device_mesh) fn with_publication(
        &self,
        next: Publication,
    ) -> Result<Self> {
        if self.publication.as_ref() == Some(&next) {
            return Ok(self.clone());
        }
        let expected = match &self.publication {
            Some(old) => old
                .revision()
                .checked_add(1)
                .ok_or("subnet publication revision exhausted")?,
            None => 1,
        };
        if next.revision() != expected {
            return Err("local subnet publication skipped or reset its revision".into());
        }
        let mut result = self.clone();
        result.publication = Some(next);
        result.finish()
    }
    pub(in crate::service::device_mesh) fn with_observation(
        &self,
        router: [u8; 32],
        next: Publication,
    ) -> Result<Self> {
        if router == self.local || router == [0; 32] {
            return Err("invalid subnet observation router".into());
        }
        if let Some(old) = self.observations.get(&router) {
            if old == &next {
                return Ok(self.clone());
            }
            if next.revision() <= old.revision() {
                return Err("subnet observation is stale or conflicts at the same revision".into());
            }
        } else if self.observations.len() >= crate::service::MAX_ACCOUNT_DEVICES {
            return Err("subnet observation history is full; no record was evicted".into());
        }
        let mut result = self.clone();
        result.observations.insert(router, next);
        result.finish()
    }
    fn follows(&self, old: &Self) -> bool {
        if self.account != old.account
            || self.local != old.local
            || old.revision.checked_add(1) != Some(self.revision)
        {
            return false;
        }
        let policy_changed = self.policy != old.policy;
        let publication_changed = self.publication != old.publication;
        let observations_changed = self.observations != old.observations;
        if usize::from(policy_changed)
            + usize::from(publication_changed)
            + usize::from(observations_changed)
            != 1
        {
            return false;
        }
        if policy_changed {
            return old.with_policy(self.policy.clone()).ok().as_ref() == Some(self);
        }
        if publication_changed {
            return self.publication.as_ref().is_some_and(|next| {
                old.with_publication(next.clone()).ok().as_ref() == Some(self)
            });
        }
        let mut changed = self
            .observations
            .iter()
            .filter(|(router, value)| old.observations.get(*router) != Some(*value));
        let Some((router, publication)) = changed.next() else {
            return false;
        };
        if changed.next().is_some() {
            return false;
        }
        old.with_observation(*router, publication.clone())
            .ok()
            .as_ref()
            == Some(self)
    }
    fn wire(&self) -> Result<Wire> {
        self.validate(self.account, self.local)?;
        Ok(Wire {
            version: 1,
            account: self.account,
            local: self.local,
            revision: self.revision,
            policy: String::from_utf8(self.policy.encode().map_err(detail)?).map_err(text)?,
            publication: self
                .publication
                .as_ref()
                .map(|p| {
                    p.encode()
                        .map_err(detail)
                        .and_then(|b| String::from_utf8(b).map_err(text))
                })
                .transpose()?,
            observations: self
                .observations
                .iter()
                .map(|(router, publication)| {
                    Ok(Observed {
                        router: *router,
                        publication: String::from_utf8(publication.encode().map_err(detail)?)
                            .map_err(text)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        })
    }
    fn from_wire(wire: Wire, account: [u8; 32], local: [u8; 32]) -> Result<Self> {
        if wire.version != 1 || wire.observations.len() > crate::service::MAX_ACCOUNT_DEVICES {
            return Err("unsupported or oversized subnet checkpoint".into());
        }
        let policy = Policy::decode(wire.policy.as_bytes(), account).map_err(detail)?;
        let publication = wire
            .publication
            .as_ref()
            .map(|value| Publication::decode(value.as_bytes()).map_err(detail))
            .transpose()?;
        let mut observations = BTreeMap::new();
        let mut previous = None;
        for observed in wire.observations {
            if previous.is_some_and(|key| key >= observed.router) {
                return Err("subnet observation keys are duplicate or unordered".into());
            }
            previous = Some(observed.router);
            observations.insert(
                observed.router,
                Publication::decode(observed.publication.as_bytes()).map_err(detail)?,
            );
        }
        let value = Self {
            account: wire.account,
            local: wire.local,
            revision: wire.revision,
            policy,
            publication,
            observations,
        };
        value.validate(account, local)?;
        value.encode()?;
        Ok(value)
    }
    fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.wire()?).map_err(text)?;
        if bytes.len() > LIMIT {
            return Err("subnet checkpoint exceeds bound".into());
        }
        Ok(bytes)
    }
}
impl Store {
    pub(in crate::service::device_mesh) fn subnet_checkpoint(
        &self,
        local: [u8; 32],
    ) -> Result<Option<Checkpoint>> {
        self.check_named()?;
        if self.subnet_pending || read(&self.directory, NEXT)?.is_some() {
            return Err("subnet publication requires explicit recovery".into());
        }
        read(&self.directory, STATE)?
            .map(|bytes| {
                self.decode_subnet(&bytes, local)
                    .map(|(_, checkpoint)| checkpoint)
            })
            .transpose()
    }
    fn decode_subnet(&self, bytes: &[u8], local: [u8; 32]) -> Result<(Staged, Checkpoint)> {
        if bytes.len() > LIMIT {
            return Err("subnet checkpoint exceeds bound".into());
        }
        let staged: Staged = serde_json::from_slice(bytes).map_err(text)?;
        let value = Checkpoint::from_wire(staged.checkpoint.clone(), self.account, local)?;
        Ok((staged, value))
    }
    /// Explicit opt-in only. Existing desired state is returned, never reset.
    pub(in crate::service::device_mesh) fn initialize_subnet(
        &mut self,
        local: [u8; 32],
    ) -> Result<Checkpoint> {
        if let Some(current) = self.subnet_checkpoint(local)? {
            return Ok(current);
        }
        let initial = Checkpoint::empty(self.account, local);
        self.save_subnet(local, None, &initial)?;
        Ok(initial)
    }
    /// The original owner clears affected ephemeral selections before this call.
    /// Finite synchronous I/O cannot detach a writer at an await boundary.
    pub(in crate::service::device_mesh) fn save_subnet(
        &mut self,
        local: [u8; 32],
        expected: Option<&Checkpoint>,
        next: &Checkpoint,
    ) -> Result<()> {
        self.check_named()?;
        next.validate(self.account, local)?;
        if self.subnet_pending {
            return Err("original subnet publication requires recovery".into());
        }
        let old = read(&self.directory, STATE)?;
        let decoded = old
            .as_ref()
            .map(|bytes| {
                self.decode_subnet(bytes, local)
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
            self.subnet_expected = Some(Expected {
                bytes: old.clone().ok_or("Existing subnet bytes absent")?,
                identity: Some(file_identity(&self.directory, STATE)?),
            });
            self.subnet_pending = true;
            return self.recover_subnet(local);
        }
        if expected.is_some_and(|old| !next.follows(old)) || (expected.is_none() && !next.initial())
        {
            return Err("subnet checkpoint is not an exact monotonic successor".into());
        }
        let stage = Staged {
            previous: old.as_ref().map(|bytes| Sha256::digest(bytes).into()),
            checkpoint: next.wire()?,
        };
        let bytes = serde_json::to_vec(&stage).map_err(text)?;
        if bytes.len() > LIMIT {
            return Err("subnet stage exceeds bound".into());
        }
        self.subnet_pending = true;
        self.subnet_expected = Some(Expected {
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
        self.subnet_expected
            .as_mut()
            .ok_or("Subnet write identity absent")?
            .identity = Some((stat.st_dev, stat.st_ino));
        let mut file = File::from(fd);
        file.write_all(&bytes).map_err(text)?;
        file.sync_all().map_err(text)?;
        fs::fsync(&self.directory).map_err(text)?;
        self.recover_subnet(local)
    }
    pub(in crate::service::device_mesh) fn recover_subnet(
        &mut self,
        local: [u8; 32],
    ) -> Result<()> {
        self.subnet_pending = true;
        self.check_named()?;
        if let Some(bytes) = read(&self.directory, NEXT)? {
            self.check_subnet_expected(NEXT, &bytes)?;
            let (stage, next) = self.decode_subnet(&bytes, local)?;
            let current = read(&self.directory, STATE)?;
            if stage.previous != current.as_ref().map(|bytes| Sha256::digest(bytes).into()) {
                return Err("subnet checkpoint predecessor differs; evidence retained".into());
            }
            if let Some(bytes) = &current {
                let (_, old) = self.decode_subnet(bytes, local)?;
                if !next.follows(&old) {
                    return Err("subnet staged transition is not monotonic".into());
                }
            } else if !next.initial() {
                return Err("initial subnet stage contains unexplained state".into());
            }
            if self.subnet_expected.is_none() {
                self.subnet_expected = Some(Expected {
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
        self.check_subnet_expected(STATE, &bytes)?;
        self.decode_subnet(&bytes, local)?;
        if self.subnet_expected.is_none() {
            self.subnet_expected = Some(Expected {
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
        self.check_subnet_expected(STATE, &after)?;
        self.subnet_pending = false;
        self.subnet_expected = None;
        Ok(())
    }
    fn check_subnet_expected(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if let Some(expected) = &self.subnet_expected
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
#[path = "subnet_checkpoint_tests.rs"]
mod tests;
