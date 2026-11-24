//! Durable resource identities for one account's sync attachment.
//! Callers hold the existing attachment operation lock and check current rights.

use super::{
    Error, Result, SyncSet, entries_resource, files_resource, is_hex, manifest_resource,
    resource_metadata, storage, validate_account, validate_id,
};
use cap_std::fs::Dir;
use centeral_sdk::protocol::{ResourceKind, ResourceRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_BYTES: usize = 64 * 1024;
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourcePin {
    kind: ResourceKind,
    #[serde(deserialize_with = "required_option")]
    public_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BundleJournal {
    version: u32,
    account_id: String,
    app_id: String,
    set_id: String,
    fresh: bool,
    /// Separate from known identities: a received registration key does not
    /// establish current local ownership until capability checks complete.
    #[serde(default)]
    initial_admission_complete: bool,
    #[serde(deserialize_with = "required_option")]
    intent_metadata: Option<BTreeMap<String, String>>,
    resources: BTreeMap<String, ResourcePin>,
}

fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

fn failure(message: &str) -> Error {
    Error::Centeral(format!(
        "Sync resource binding: {message}. Local files and saved identities are kept."
    ))
}

fn name(id: &str) -> Result<String> {
    validate_id(id)?;
    Ok(format!("{id}.bundle.json"))
}

fn expected(id: &str) -> BTreeMap<String, ResourceKind> {
    BTreeMap::from([
        (files_resource(id), ResourceKind::Hyperdrive),
        (manifest_resource(id), ResourceKind::KeyValue),
        (entries_resource(id), ResourceKind::AppendOnlyLog),
    ])
}

impl BundleJournal {
    /// Establish intent before any registration. Reopening never replaces saved
    /// intent with the current display name or resets already observed keys.
    #[cfg(test)]
    pub(super) fn open(state: &Dir, set: &SyncSet) -> Result<Self> {
        Self::open_for(state, set, super::APP_ID)
    }

    pub(super) fn open_for(state: &Dir, set: &SyncSet, app_id: &str) -> Result<Self> {
        if let Some(journal) = Self::load(state, set, app_id)? {
            return Ok(journal);
        }
        let account = set.account_id.as_deref().ok_or(Error::UnconfirmedAccount)?;
        let journal = Self {
            version: VERSION,
            account_id: account.into(),
            app_id: app_id.into(),
            set_id: set.id.clone(),
            fresh: set.resource_creation_pending,
            initial_admission_complete: false,
            intent_metadata: set
                .resource_creation_pending
                .then(|| resource_metadata(set)),
            resources: expected(&set.id)
                .into_iter()
                .map(|(id, kind)| {
                    (
                        id,
                        ResourcePin {
                            kind,
                            public_key: None,
                        },
                    )
                })
                .collect(),
        };
        journal.validate(set, app_id)?;
        journal.persist(state)?;
        Ok(journal)
    }

    fn load(state: &Dir, set: &SyncSet, app_id: &str) -> Result<Option<Self>> {
        validate_id(&set.id)?;
        let account = set.account_id.as_deref().ok_or(Error::UnconfirmedAccount)?;
        validate_account(account)?;
        let path = name(&set.id)?;
        if let Some((bytes, _)) = storage::read_optional_bounded(state, &path, MAX_BYTES)? {
            let journal: Self = serde_json::from_slice(&bytes)?;
            journal.validate(set, app_id)?;
            return Ok(Some(journal));
        }
        Ok(None)
    }

    fn validate(&self, set: &SyncSet, app_id: &str) -> Result<()> {
        if self.version != VERSION
            || self.app_id != app_id
            || !centeral_sdk::protocol::validate_app_id(app_id)
            || self.set_id != set.id
            || set.account_id.as_deref() != Some(self.account_id.as_str())
        {
            return Err(failure("the account, application or attachment changed"));
        }
        let kinds = expected(&self.set_id);
        if self.resources.len() != kinds.len()
            || kinds.iter().any(|(id, kind)| {
                self.resources.get(id).is_none_or(|pin| {
                    pin.kind != *kind || pin.public_key.as_ref().is_some_and(|key| !is_hex(key, 64))
                })
            })
        {
            return Err(failure("the saved resource descriptors are invalid"));
        }
        if self.initial_admission_complete
            && self.resources.values().any(|pin| pin.public_key.is_none())
        {
            return Err(failure("completed admission has an unbound resource"));
        }
        match (&self.intent_metadata, self.fresh) {
            (Some(metadata), true)
                if metadata.len() == 3
                    && metadata.get("centeralsync.set_id") == Some(&self.set_id)
                    && metadata.get("centeralsync.alpha").map(String::as_str) == Some("true")
                    && metadata.contains_key("centeralsync.name") => {}
            (None, false) => {}
            _ => return Err(failure("the saved creation intent is invalid")),
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn is_fresh(&self) -> bool {
        self.fresh
    }

    pub(super) fn requires_initial_owner(&self) -> bool {
        self.fresh && !self.initial_admission_complete
    }

    /// Use this exact saved metadata for fresh registrations and recovery of an
    /// unknown first reply. LocalOwner validation belongs to the access layer.
    pub(super) fn creation_metadata(&self) -> Option<&BTreeMap<String, String>> {
        self.intent_metadata.as_ref()
    }

    fn validate_record(&self, record: &ResourceRecord) -> Result<()> {
        let Some(pin) = self.resources.get(&record.key.resource_id) else {
            return Err(failure("an unexpected resource was returned"));
        };
        if record.key.app_id != self.app_id
            || record.kind != pin.kind
            || !is_hex(&record.public_key, 64)
            || record.metadata.get("centeralsync.set_id") != Some(&self.set_id)
            || pin
                .public_key
                .as_ref()
                .is_some_and(|key| key != &record.public_key)
            || self
                .intent_metadata
                .as_ref()
                .is_some_and(|metadata| metadata != &record.metadata)
        {
            return Err(failure("a resource descriptor or public key changed"));
        }
        Ok(())
    }

    /// Validate a fresh current listing before registrations or use. Every known
    /// key must still exist; missing known resources are never recreated.
    pub(super) fn validate_known(&self, bundle: &BTreeMap<String, ResourceRecord>) -> Result<()> {
        for (id, record) in bundle {
            if id != &record.key.resource_id {
                return Err(failure(
                    "a listed resource key does not match its descriptor",
                ));
            }
            self.validate_record(record)?;
        }
        if self
            .resources
            .iter()
            .any(|(id, pin)| pin.public_key.is_some() && !bundle.contains_key(id))
        {
            return Err(failure(
                "a previously bound resource is missing; restore its access before retrying",
            ));
        }
        Ok(())
    }

    /// Pin a validated registration reply before another RPC. This records its
    /// identity, not ownership admission. For an unknown first reply recovered
    /// from a listing, the caller checks LocalOwner before initial observation.
    pub(super) fn record(&mut self, state: &Dir, record: &ResourceRecord) -> Result<()> {
        if !self.fresh {
            return Err(failure(
                "an existing attachment must bind a complete resource bundle",
            ));
        }
        self.validate_record(record)?;
        let mut candidate = self.clone();
        candidate
            .resources
            .get_mut(&record.key.resource_id)
            .expect("descriptor checked")
            .public_key = Some(record.public_key.clone());
        candidate.persist(state)?;
        *self = candidate;
        Ok(())
    }

    /// Legacy/attached bundles obtain an honest first binding only when complete
    /// and after ordinary current rights checks; no ownership claim is invented.
    pub(super) fn record_bundle(
        &mut self,
        state: &Dir,
        bundle: &BTreeMap<String, ResourceRecord>,
    ) -> Result<()> {
        self.validate_known(bundle)?;
        if bundle.len() != self.resources.len()
            || self.resources.keys().any(|id| !bundle.contains_key(id))
        {
            return Err(failure("the complete resource bundle is not available"));
        }
        let mut candidate = self.clone();
        for (id, record) in bundle {
            candidate
                .resources
                .get_mut(id)
                .expect("descriptor checked")
                .public_key = Some(record.public_key.clone());
        }
        // The caller has checked every current identity and required ownership
        // before completing initial admission. Identity pins alone do not suffice.
        candidate.initial_admission_complete = true;
        candidate.persist(state)?;
        *self = candidate;
        Ok(())
    }

    fn persist(&self, state: &Dir) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_BYTES {
            return Err(failure("the resource journal exceeds its size limit"));
        }
        storage::atomic_write(state, &name(&self.set_id)?, &bytes)
    }
}

/// Sharing review/apply can check existing pins without establishing a new
/// binding. The caller separately validates the complete current bundle/rights.
#[cfg(test)]
fn validate_saved(state: &Dir, set: &SyncSet, bundle: &[ResourceRecord]) -> Result<()> {
    validate_saved_for(state, set, bundle, super::APP_ID)
}

pub(super) fn validate_saved_for(
    state: &Dir,
    set: &SyncSet,
    bundle: &[ResourceRecord],
    app_id: &str,
) -> Result<()> {
    let Some(journal) = BundleJournal::load(state, set, app_id)? else {
        return Ok(());
    };
    let mut records = BTreeMap::new();
    for record in bundle {
        if records
            .insert(record.key.resource_id.clone(), record.clone())
            .is_some()
        {
            return Err(failure("a resource descriptor was returned more than once"));
        }
    }
    journal.validate_known(&records)
}

/// Explicit detach/new-binding operation only; never call this after a failed
/// lookup, access check, mode change or uncertain registration.
pub(super) fn clear(state: &Dir, id: &str) -> Result<()> {
    storage::remove(state, &name(id)?)?;
    #[cfg(unix)]
    storage::sync_directory(state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::APP_ID;
    use centeral_sdk::protocol::ResourceKey;

    fn set(fresh: bool) -> SyncSet {
        serde_json::from_value(serde_json::json!({
            "id": "11".repeat(16), "name": "Original name", "local_root": "/owned-test",
            "account_id": "aa".repeat(32), "resource_creation_pending": fresh,
            "mode": "send_receive"
        }))
        .unwrap()
    }

    fn records(set: &SyncSet) -> BTreeMap<String, ResourceRecord> {
        expected(&set.id)
            .into_iter()
            .enumerate()
            .map(|(index, (id, kind))| {
                (
                    id.clone(),
                    ResourceRecord {
                        key: ResourceKey {
                            app_id: APP_ID.into(),
                            resource_id: id,
                        },
                        display_name: "Owned test descriptor".into(),
                        kind,
                        public_key: format!("{:064x}", index + 1),
                        metadata: resource_metadata(set),
                    },
                )
            })
            .collect()
    }

    fn state() -> (tempfile::TempDir, Dir) {
        let temp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        (temp, dir)
    }

    fn bytes(state: &Dir, set: &SyncSet) -> Vec<u8> {
        storage::read_optional_bounded(state, &name(&set.id).unwrap(), MAX_BYTES)
            .unwrap()
            .unwrap()
            .0
    }

    #[test]
    fn fresh_intent_and_partial_reply_survive_rename_completion_and_restart() {
        let (_temp, state) = state();
        let mut set = set(true);
        let original_metadata = resource_metadata(&set);
        let bundle = records(&set);
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        assert!(journal.is_fresh());
        assert_eq!(journal.creation_metadata(), Some(&original_metadata));
        let first = bundle.values().next().unwrap();
        journal.record(&state, first).unwrap();
        set.name = "Later local display name".into();
        set.resource_creation_pending = false;
        let reopened = BundleJournal::open(&state, &set).unwrap();
        assert_eq!(reopened, journal);
        assert_eq!(reopened.creation_metadata(), Some(&original_metadata));
        assert!(reopened.validate_known(&BTreeMap::new()).is_err());
        reopened.validate_known(&bundle).unwrap();
    }

    #[test]
    fn known_public_key_cannot_disappear_or_be_replaced_in_memory_or_on_disk() {
        let (_temp, state) = state();
        let set = set(true);
        let mut bundle = records(&set);
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        journal.record_bundle(&state, &bundle).unwrap();
        let original = journal.clone();
        let before = bytes(&state, &set);
        let key = bundle.keys().next().unwrap().clone();
        let removed = bundle.remove(&key).unwrap();
        assert!(journal.record_bundle(&state, &bundle).is_err());
        bundle.insert(key.clone(), removed.clone());
        bundle.get_mut(&key).unwrap().public_key = "ff".repeat(32);
        assert!(journal.record(&state, &bundle[&key]).is_err());
        assert!(journal.record_bundle(&state, &bundle).is_err());
        assert_eq!(journal, original);
        assert_eq!(bytes(&state, &set), before);
    }

    #[test]
    fn incomplete_legacy_bundle_does_not_pin_partial_or_claim_fresh_ownership() {
        let (_temp, state) = state();
        let set = set(false);
        let mut bundle = records(&set);
        for record in bundle.values_mut() {
            record
                .metadata
                .insert("foreign.annotation".into(), "retained".into());
        }
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        assert!(!journal.is_fresh());
        assert!(journal.creation_metadata().is_none());
        let original = journal.clone();
        let before = bytes(&state, &set);
        let first = bundle.values().next().unwrap().clone();
        assert!(journal.record(&state, &first).is_err());
        let partial = BTreeMap::from([(first.key.resource_id.clone(), first)]);
        assert!(journal.record_bundle(&state, &partial).is_err());
        assert_eq!(journal, original);
        assert_eq!(bytes(&state, &set), before);
        journal.record_bundle(&state, &bundle).unwrap();
        assert_eq!(BundleJournal::open(&state, &set).unwrap(), journal);
    }

    #[test]
    fn changed_account_or_saved_application_binding_is_rejected_without_rewriting() {
        let (_temp, state) = state();
        let mut set = set(true);
        BundleJournal::open(&state, &set).unwrap();
        let before = bytes(&state, &set);
        set.account_id = Some("bb".repeat(32));
        assert!(BundleJournal::open(&state, &set).is_err());
        assert_eq!(bytes(&state, &set), before);
        set.account_id = Some("aa".repeat(32));
        let mut changed: serde_json::Value = serde_json::from_slice(&before).unwrap();
        changed["app_id"] = serde_json::json!("other.application");
        let changed = serde_json::to_vec(&changed).unwrap();
        storage::atomic_write(&state, &name(&set.id).unwrap(), &changed).unwrap();
        assert!(BundleJournal::open(&state, &set).is_err());
        assert_eq!(bytes(&state, &set), changed);
    }

    #[test]
    fn fresh_recovery_requires_exact_saved_intent_and_expected_kind() {
        let (_temp, state) = state();
        let set = set(true);
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        let original = journal.clone();
        let mut record = records(&set).into_values().next().unwrap();
        record
            .metadata
            .insert("centeralsync.name".into(), "Unrelated name".into());
        assert!(journal.record(&state, &record).is_err());
        record.metadata = resource_metadata(&set);
        record.kind = ResourceKind::BlobStore;
        assert!(journal.record(&state, &record).is_err());
        assert_eq!(journal, original);
    }

    #[test]
    fn failed_persistence_does_not_accept_a_resource_pin() {
        let (temp, state) = state();
        let set = set(true);
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        let original = journal.clone();
        let path = temp.path().join(name(&set.id).unwrap());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let record = records(&set).into_values().next().unwrap();
        assert!(journal.record(&state, &record).is_err());
        assert_eq!(journal, original);
        assert!(path.is_dir());
    }

    #[test]
    fn sharing_validation_is_read_only_and_rejects_replacements_and_duplicates() {
        let (_temp, state) = state();
        let set = set(false);
        let bundle = records(&set);
        let mut list: Vec<_> = bundle.values().cloned().collect();
        validate_saved(&state, &set, &list).unwrap();
        assert!(
            storage::read_optional_bounded(&state, &name(&set.id).unwrap(), MAX_BYTES)
                .unwrap()
                .is_none()
        );
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        journal.record_bundle(&state, &bundle).unwrap();
        let before = bytes(&state, &set);
        validate_saved(&state, &set, &list).unwrap();
        list[0].public_key = "ff".repeat(32);
        assert!(validate_saved(&state, &set, &list).is_err());
        list = bundle.values().cloned().collect();
        list.push(list[0].clone());
        assert!(validate_saved(&state, &set, &list).is_err());
        assert_eq!(bytes(&state, &set), before);
    }

    #[test]
    fn explicit_detach_clears_old_binding_but_unknown_fields_never_reset_it() {
        let (_temp, state) = state();
        let set = set(true);
        BundleJournal::open(&state, &set).unwrap();
        let mut changed: serde_json::Value = serde_json::from_slice(&bytes(&state, &set)).unwrap();
        changed["future_semantics"] = serde_json::json!(true);
        let changed = serde_json::to_vec(&changed).unwrap();
        storage::atomic_write(&state, &name(&set.id).unwrap(), &changed).unwrap();
        assert!(BundleJournal::open(&state, &set).is_err());
        assert_eq!(bytes(&state, &set), changed);
        clear(&state, &set.id).unwrap();
        assert!(
            storage::read_optional_bounded(&state, &name(&set.id).unwrap(), MAX_BYTES)
                .unwrap()
                .is_none()
        );
        let rebound = BundleJournal::open(&state, &set).unwrap();
        assert!(
            rebound
                .resources
                .values()
                .all(|pin| pin.public_key.is_none())
        );
    }

    #[test]
    fn missing_pin_field_and_oversized_state_are_rejected_without_resetting() {
        let (_temp, state) = state();
        let set = set(false);
        let mut journal = BundleJournal::open(&state, &set).unwrap();
        journal.record_bundle(&state, &records(&set)).unwrap();
        let mut changed: serde_json::Value = serde_json::from_slice(&bytes(&state, &set)).unwrap();
        changed["resources"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("public_key");
        let changed = serde_json::to_vec(&changed).unwrap();
        storage::atomic_write(&state, &name(&set.id).unwrap(), &changed).unwrap();
        assert!(BundleJournal::open(&state, &set).is_err());
        assert_eq!(bytes(&state, &set), changed);
        let oversized = vec![b' '; MAX_BYTES + 1];
        storage::atomic_write(&state, &name(&set.id).unwrap(), &oversized).unwrap();
        assert!(BundleJournal::open(&state, &set).is_err());
        assert_eq!(
            state.metadata(name(&set.id).unwrap()).unwrap().len(),
            oversized.len() as u64
        );
    }
}
