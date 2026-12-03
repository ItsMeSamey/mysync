//! Private staging keeps unfinished creations out of legacy clients' active sets.
//! Every mutation holds the same cross-process operation lock as ordinary sync.
use super::{
    APP_ID, AvailableSet, Client, Error, Result, SyncEngine, SyncMode, SyncSet,
    can_share_new_space, centeral_error, fallback_name, is_hex, storage, sync_access,
    validate_account, validate_id,
};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::Dir;
use centeral_sdk::protocol::ResourceRecord;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

mod detach;

const FILE: &str = "pending-creations.json";
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// A saved setup, not an active folder. Keep this exact snapshot for Retry/Cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSyncCreation {
    pub set: SyncSet,
    nonce: String,
    restores_unconfirmed: bool,
    ready_for_sharing: bool,
}
impl PendingSyncCreation {
    /// This setup originated offline. Bound confirmation cancellation restores
    /// its original unconfirmed row; when requires_account_confirmation is true,
    /// no row was committed and Cancel removes only the retained offline intent.
    pub fn restores_unconfirmed_attachment(&self) -> bool {
        self.restores_unconfirmed
    }
    /// Confirm using confirm_pending_creation with this complete nonce-bound snapshot.
    pub fn requires_account_confirmation(&self) -> bool {
        self.set.account_id.is_none()
    }
    pub fn ready_for_sharing(&self) -> bool {
        self.ready_for_sharing
    }
    pub fn creates_new_space(&self) -> bool {
        self.set.resource_creation_pending
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootIdentity {
    device: u64,
    inode: u64,
}
impl RootIdentity {
    fn of(root: &Dir) -> Result<Self> {
        let meta = root.dir_metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Hidden,
    Ready,
    Publishing,
    Cancelling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    Create,
    AttachExisting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    nonce: String,
    origin: Origin,
    initial_bundle: Option<Vec<ResourceRecord>>,
    set: SyncSet,
    root: RootIdentity,
    ancestry: Vec<RootIdentity>,
    phase: Phase,
    original_unconfirmed: Option<SyncSet>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineIntent {
    nonce: String,
    set: SyncSet,
    root: RootIdentity,
    ancestry: Vec<RootIdentity>,
}
impl Stage {
    fn public(&self) -> PendingSyncCreation {
        PendingSyncCreation {
            set: self.set.clone(),
            nonce: self.nonce.clone(),
            restores_unconfirmed: self.original_unconfirmed.is_some(),
            ready_for_sharing: self.phase == Phase::Ready,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u32,
    app_id: String,
    entries: Vec<Stage>,
    offline: Vec<OfflineIntent>,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            app_id: APP_ID.into(),
            entries: Vec::new(),
            offline: Vec::new(),
        }
    }
}

fn new_nonce() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn stale() -> Error {
    Error::Centeral(
        "This pending folder setup changed. Refresh and review it before retrying or cancelling."
            .into(),
    )
}
fn pending_overlap() -> Error {
    Error::Centeral("This folder already has a pending setup. Retry or cancel that saved setup before creating another.".into())
}
fn published() -> Error {
    Error::Centeral("This folder setup is already active. Refresh its details; use the ordinary folder removal action to detach it.".into())
}
fn state_existing(engine: &SyncEngine) -> Result<Option<Dir>> {
    match engine.config_root.open_dir_nofollow("state") {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn state_for_write(engine: &SyncEngine) -> Result<Dir> {
    let state = engine.state_dir()?;
    #[cfg(unix)]
    storage::sync_directory(&engine.config_root)?;
    Ok(state)
}
fn validate(store: &Store, app_id: &str) -> Result<()> {
    if store.version != 1
        || store.app_id != app_id
        || !centeral_sdk::protocol::validate_app_id(app_id)
    {
        return Err(stale());
    }
    let mut ids = BTreeSet::new();
    for stage in &store.entries {
        let set = &stage.set;
        validate_id(&set.id)?;
        validate_account(set.account_id.as_deref().ok_or(Error::UnconfirmedAccount)?)?;
        if !ids.insert(&set.id)
            || !is_hex(&stage.nonce, 32)
            || stage.ancestry.last() != Some(&stage.root)
            || (set.mode == SyncMode::ReceiveOnly && stage.origin != Origin::AttachExisting)
            || set.resource_creation_pending != (stage.origin == Origin::Create)
            || set.name.trim().len() > 240
            || set.local_root.as_os_str().is_empty()
        {
            return Err(stale());
        }
        if let Some(original) = &stage.original_unconfirmed {
            let mut confirmed = original.clone();
            if original.account_id.is_some() {
                return Err(stale());
            }
            confirmed.account_id = set.account_id.clone();
            confirmed.resource_creation_pending = stage.origin == Origin::Create;
            if confirmed != *set {
                return Err(stale());
            }
        } else if matches!(stage.phase, Phase::Prepared | Phase::Cancelling)
            || !set.enabled
            || set.last_sync_ms.is_some()
            || !set.preserved_copies.is_empty()
        {
            return Err(stale());
        }
        match (&stage.initial_bundle, stage.origin) {
            (None, Origin::Create) => {}
            (Some(bundle), Origin::AttachExisting)
                if bundle.len() == 3
                    && sync_access::bundle_identities(app_id, &set.id, bundle)?.len() == 3 => {}
            _ => return Err(stale()),
        }
    }
    let mut offline_ids = BTreeSet::new();
    for intent in &store.offline {
        validate_id(&intent.set.id)?;
        if !offline_ids.insert(&intent.set.id)
            || !is_hex(&intent.nonce, 32)
            || intent.set.account_id.is_some()
            || !intent.set.resource_creation_pending
            || !intent.set.mode.publishes()
            || intent.ancestry.last() != Some(&intent.root)
        {
            return Err(stale());
        }
    }
    Ok(())
}
#[cfg(test)]
fn load(state: &Dir) -> Result<Store> {
    load_for(state, APP_ID)
}

fn load_for(state: &Dir, app_id: &str) -> Result<Store> {
    let Some((bytes, _)) = storage::read_optional_bounded(state, FILE, MAX_BYTES)? else {
        return Ok(Store {
            app_id: app_id.into(),
            ..Store::default()
        });
    };
    let store: Store = serde_json::from_slice(&bytes)?;
    validate(&store, app_id)?;
    Ok(store)
}
#[cfg(test)]
fn save(state: &Dir, store: &Store) -> Result<()> {
    save_for(state, store, APP_ID)
}

fn save_for(state: &Dir, store: &Store, app_id: &str) -> Result<()> {
    validate(store, app_id)?;
    let bytes = serde_json::to_vec(store)?;
    if bytes.len() > MAX_BYTES {
        return Err(Error::Centeral(
            "Too much pending folder setup metadata; existing setups were retained.".into(),
        ));
    }
    storage::atomic_write(state, FILE, &bytes)
}
fn exact_index(store: &Store, expected: &PendingSyncCreation) -> Result<usize> {
    store
        .entries
        .iter()
        .position(|entry| entry.public() == *expected)
        .ok_or_else(stale)
}
fn ancestry(path: &Path, root: &Dir) -> Result<Vec<RootIdentity>> {
    Ok(storage::directory_ancestry(path, root)?
        .into_iter()
        .map(|(device, inode)| RootIdentity { device, inode })
        .collect())
}
fn same_request(
    set: &SyncSet,
    account: &str,
    name: &str,
    root: &Path,
    groups: &[String],
    mode: SyncMode,
) -> bool {
    set.account_id.as_deref() == Some(account)
        && set.name == name
        && set.local_root == root
        && set.group_ids == groups
        && set.mode == mode
}
fn same_publication_binding(current: &SyncSet, expected: &SyncSet) -> bool {
    current.id == expected.id
        && current.name == expected.name
        && current.account_id == expected.account_id
        && current.local_root == expected.local_root
        && current.group_ids == expected.group_ids
        && current.mode == expected.mode
        && !current.resource_creation_pending
}

fn complete_metadata(state: &Dir, store: &mut Store, index: usize, app_id: &str) -> Result<()> {
    let id = store.entries[index].set.id.clone();
    let mut completed = store.clone();
    completed.entries.remove(index);
    completed.offline.retain(|intent| intent.set.id != id);
    #[cfg(test)]
    publication_cleanup_fault::before_write(state)?;
    save_for(state, &completed, app_id)?;
    *store = completed;
    Ok(())
}
fn same_offline(left: &SyncSet, right: &SyncSet) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.resource_creation_pending = true;
    right.resource_creation_pending = true;
    // Scheduling and progress may change before explicit account confirmation.
    // The current exact row is captured by Stage and restored on cancellation.
    left.enabled = right.enabled;
    left.last_sync_ms = right.last_sync_ms;
    left.preserved_copies = right.preserved_copies.clone();
    left == right && left.account_id.is_none()
}

impl SyncEngine {
    /// Does not create a state directory or reinterpret an unreadable journal as empty.
    pub fn pending_creations(&self) -> Result<Vec<PendingSyncCreation>> {
        let _lock = self
            .application
            .as_ref()
            .map(|_| storage::lock(&self.config_root))
            .transpose()?;
        self.check_application_store()?;
        let Some(state) = state_existing(self)? else {
            return Ok(Vec::new());
        };
        let (config, store) = detach::pending_snapshot(self, &state)?;
        let mut pending = store.entries.iter().map(Stage::public).collect::<Vec<_>>();
        for intent in &store.offline {
            if store
                .entries
                .iter()
                .any(|stage| stage.set.id == intent.set.id)
            {
                continue;
            }
            if let Some(current) = config.sets.iter().find(|set| set.id == intent.set.id) {
                if !same_offline(current, &intent.set) {
                    return Err(stale());
                }
                continue;
            }
            pending.push(PendingSyncCreation {
                nonce: intent.nonce.clone(),
                set: intent.set.clone(),
                restores_unconfirmed: true,
                ready_for_sharing: false,
            });
        }
        Ok(pending)
    }

    /// Durable before the new unconfirmed row is exposed to legacy readers.
    pub(super) fn record_offline_creation(&self, set: &SyncSet, root: &Dir) -> Result<()> {
        if set.account_id.is_some() || !set.resource_creation_pending || !set.mode.publishes() {
            return Err(stale());
        }
        let state = state_for_write(self)?;
        let mut store = load_for(&state, self.application_id())?;
        let identity = RootIdentity::of(root)?;
        let ancestors = ancestry(&set.local_root, root)?;
        if let Some(previous) = store.offline.iter().find(|entry| entry.set.id == set.id) {
            return if previous.set == *set
                && previous.root == identity
                && previous.ancestry == ancestors
            {
                Ok(())
            } else {
                Err(stale())
            };
        }
        if store.entries.iter().any(|entry| entry.set.id == set.id) {
            return Err(stale());
        }
        let intent = OfflineIntent {
            nonce: new_nonce(),
            set: set.clone(),
            root: identity,
            ancestry: ancestors,
        };
        store.offline.push(intent);
        save_for(&state, &store, self.application_id())
    }

    pub(super) fn require_no_staged_creation(&self, id: &str) -> Result<()> {
        let Some(state) = state_existing(self)? else {
            return Ok(());
        };
        if load_for(&state, self.application_id())?
            .entries
            .iter()
            .any(|stage| stage.set.id == id)
        {
            return Err(pending_overlap());
        }
        Ok(())
    }

    /// Read-only under the caller's operation lock and freshly reloaded config.
    /// Used by explicit sharing review; it does not create grants or publish a row.
    pub(super) fn validate_pending_creation(&self, expected: &PendingSyncCreation) -> Result<()> {
        let state = state_existing(self)?.ok_or_else(stale)?;
        let store = load_for(&state, self.application_id())?;
        let stage = &store.entries[exact_index(&store, expected)?];
        if stage.phase != Phase::Ready || self.config.sets.iter().any(|set| set.id == stage.set.id)
        {
            return Err(stale());
        }
        let root = storage::directory(&stage.set.local_root, false)?;
        if RootIdentity::of(&root)? != stage.root
            || ancestry(&stage.set.local_root, &root)? != stage.ancestry
        {
            return Err(stale());
        }
        self.check_private_storage_overlap(&stage.set.local_root, &root)?;
        self.check_root_ownership(&stage.set.local_root, &root, None)?;
        self.check_pending_root_ownership(&stage.set.local_root, &root, Some(&stage.set.id))
    }

    /// Only after explicit detach/new binding; active staged work cannot be discarded.
    pub(super) fn clear_creation_metadata(&self, id: &str) -> Result<()> {
        self.require_no_staged_creation(id)?;
        let Some(state) = state_existing(self)? else {
            return Ok(());
        };
        let mut store = load_for(&state, self.application_id())?;
        let before = store.offline.len();
        store.offline.retain(|intent| intent.set.id != id);
        if store.offline.len() != before {
            save_for(&state, &store, self.application_id())?;
        }
        Ok(())
    }

    /// Call under operation.lock alongside the existing active-root ownership check.
    pub(super) fn check_pending_root_ownership(
        &self,
        path: &Path,
        root: &Dir,
        except: Option<&str>,
    ) -> Result<()> {
        let Some(state) = state_existing(self)? else {
            return Ok(());
        };
        let identity = RootIdentity::of(root)?;
        let ancestors = ancestry(path, root)?;
        let store = load_for(&state, self.application_id())?;
        for stage in store.entries {
            if except == Some(stage.set.id.as_str()) {
                continue;
            }
            if ancestors.contains(&stage.root) || stage.ancestry.contains(&identity) {
                return Err(pending_overlap());
            }
        }
        for intent in store.offline {
            if except == Some(intent.set.id.as_str()) {
                continue;
            }
            if ancestors.contains(&intent.root) || intent.ancestry.contains(&identity) {
                return Err(pending_overlap());
            }
        }
        Ok(())
    }

    pub(super) async fn create_staged_for_account(
        &mut self,
        account_id: &str,
        name: String,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
    ) -> Result<SyncSet> {
        if mode == SyncMode::ReceiveOnly {
            return Err(Error::Centeral(
                "Receive-only folders must attach an existing sync space.".into(),
            ));
        }
        validate_account(account_id)?;
        if name.trim().len() > 240 {
            return Err(Error::SyncNameTooLong);
        }
        let name = fallback_name(&name);
        let client = self.checked_client(account_id).await?;
        let _lock = self.lock_for_mutation()?;
        let state = state_for_write(self)?;
        let mut store = load_for(&state, self.application_id())?;
        if let Some(index) = store.entries.iter().position(|stage| {
            stage.origin == Origin::Create
                && stage.original_unconfirmed.is_none()
                && same_request(&stage.set, account_id, &name, &local_root, &group_ids, mode)
        }) {
            return self
                .finish_creation(&client, &state, &mut store, index)
                .await;
        }
        check_groups(&client, account_id, &group_ids).await?;
        let root = self.attachment_roots.open(&local_root)?;
        self.check_private_storage_overlap(&local_root, &root)?;
        self.check_root_ownership(&local_root, &root, None)?;
        self.check_pending_root_ownership(&local_root, &root, None)?;
        let root_ancestry = ancestry(&local_root, &root)?;
        let stage = Stage {
            nonce: new_nonce(),
            origin: Origin::Create,
            initial_bundle: None,
            set: SyncSet {
                id: hex::encode(rand::random::<[u8; 16]>()),
                name,
                local_root,
                account_id: Some(account_id.into()),
                group_ids,
                enabled: true,
                mode,
                resource_creation_pending: true,
                last_sync_ms: None,
                preserved_copies: Vec::new(),
            },
            root: RootIdentity::of(&root)?,
            ancestry: root_ancestry,
            phase: Phase::Hidden,
            original_unconfirmed: None,
        };
        store.entries.push(stage);
        save_for(&state, &store, self.application_id())?;
        let index = store.entries.len() - 1;
        self.finish_creation(&client, &state, &mut store, index)
            .await
    }

    /// New existing-space attachments are also hidden until their exact bundle
    /// and any requested publishing grants are ready for legacy auto-sync clients.
    pub(super) async fn attach_staged_for_account(
        &mut self,
        available: &AvailableSet,
        name: String,
        local_root: PathBuf,
        group_ids: Vec<String>,
        mode: SyncMode,
        expected_bundle: Option<&[centeral_sdk::protocol::ResourceRecord]>,
    ) -> Result<SyncSet> {
        validate_id(&available.id)?;
        if name.trim().len() > 240 {
            return Err(Error::SyncNameTooLong);
        }
        let client = self.checked_client(&available.account_id).await?;
        let _lock = self.lock_for_mutation()?;
        let reviewed_bundle = if let Some(expected) = expected_bundle {
            let binding = SyncSet {
                id: available.id.clone(),
                name: available.name.clone(),
                local_root: local_root.clone(),
                account_id: Some(available.account_id.clone()),
                group_ids: group_ids.clone(),
                enabled: true,
                mode,
                resource_creation_pending: false,
                last_sync_ms: None,
                preserved_copies: Vec::new(),
            };
            let actual = sync_access::inspect_sync_bundle(&client, &binding, mode).await?;
            if actual != expected {
                return Err(stale());
            }
            Some(actual)
        } else {
            None
        };
        if let Some(current) = self.config.sets.iter().find(|set| set.id == available.id) {
            if current.account_id.as_deref() == Some(available.account_id.as_str())
                && current.local_root == local_root
                && current.mode == mode
            {
                return Ok(current.clone());
            }
            return Err(Error::Centeral("This sync space is already attached to another folder, account or mode. Review its saved attachment.".into()));
        }
        let state = state_for_write(self)?;
        let mut store = load_for(&state, self.application_id())?;
        let name = fallback_name(&name);
        if let Some(index) = store
            .entries
            .iter()
            .position(|stage| stage.set.id == available.id)
        {
            if expected_bundle.is_some_and(|expected| {
                store.entries[index].initial_bundle.as_deref() != Some(expected)
            }) || store.entries[index].origin != Origin::AttachExisting
                || !same_request(
                    &store.entries[index].set,
                    &available.account_id,
                    &name,
                    &local_root,
                    &group_ids,
                    mode,
                )
            {
                return Err(pending_overlap());
            }
            return self
                .finish_creation(&client, &state, &mut store, index)
                .await;
        }
        if store
            .offline
            .iter()
            .any(|intent| intent.set.id == available.id)
        {
            return Err(pending_overlap());
        }
        let set = SyncSet {
            id: available.id.clone(),
            name,
            local_root: local_root.clone(),
            account_id: Some(available.account_id.clone()),
            group_ids,
            enabled: true,
            mode,
            resource_creation_pending: false,
            last_sync_ms: None,
            preserved_copies: Vec::new(),
        };
        // Observe current rights before creating the chosen directory. The exact
        // observed keys become a durable first binding, never create authority.
        let bundle = match reviewed_bundle {
            Some(bundle) => bundle,
            None => sync_access::inspect_sync_bundle(&client, &set, mode).await?,
        };
        let root = self.attachment_roots.open(&local_root)?;
        self.check_private_storage_overlap(&local_root, &root)?;
        self.check_root_ownership(&local_root, &root, None)?;
        self.check_pending_root_ownership(&local_root, &root, None)?;
        self.require_no_staged_creation(&set.id)?;
        // Same explicit new-binding cleanup as attach_local: no configured or
        // staged attachment owns these old local receipts. User files/resources stay.
        storage::remove(&state, &format!("{}.json", set.id))?;
        storage::remove(&state, &format!("recase-{}.json", set.id))?;
        super::applied::clear(&state, &set.id)?;
        super::sync_bundle_journal::clear(&state, &set.id)?;
        self.clear_creation_metadata(&set.id)?;
        store.entries.push(Stage {
            nonce: new_nonce(),
            origin: Origin::AttachExisting,
            initial_bundle: Some(bundle),
            set,
            root: RootIdentity::of(&root)?,
            ancestry: ancestry(&local_root, &root)?,
            phase: Phase::Hidden,
            original_unconfirmed: None,
        });
        save_for(&state, &store, self.application_id())?;
        let index = store.entries.len() - 1;
        self.finish_creation(&client, &state, &mut store, index)
            .await
    }

    /// Whole confirmation transaction, including legacy attach-existing behavior.
    pub(super) async fn confirm_account_inner(
        &mut self,
        expected: &SyncSet,
        account_id: &str,
    ) -> Result<SyncSet> {
        self.confirm_account_transaction(expected, account_id, None)
            .await
    }

    /// Confirms only the exact orphaned offline setup shown to the user. Keeping
    /// its private nonce prevents a stale UI from confirming a replacement intent.
    pub async fn confirm_pending_creation(
        &mut self,
        expected: &PendingSyncCreation,
        account_id: &str,
    ) -> Result<SyncSet> {
        self.confirm_account_transaction(&expected.set, account_id, Some(expected))
            .await
    }

    async fn confirm_account_transaction(
        &mut self,
        expected: &SyncSet,
        account_id: &str,
        pending: Option<&PendingSyncCreation>,
    ) -> Result<SyncSet> {
        if expected.account_id.is_some() {
            return Err(stale());
        }
        let client = self.checked_client(account_id).await?;
        let _lock = self.lock_for_mutation()?;
        let state = if pending.is_some() {
            state_existing(self)?.ok_or_else(stale)?
        } else {
            state_for_write(self)?
        };
        let mut store = load_for(&state, self.application_id())?;
        if let Some(pending) = pending {
            let intent = store
                .offline
                .iter()
                .find(|intent| intent.set.id == expected.id)
                .ok_or_else(stale)?;
            let current = PendingSyncCreation {
                set: intent.set.clone(),
                nonce: intent.nonce.clone(),
                restores_unconfirmed: true,
                ready_for_sharing: false,
            };
            if current != *pending
                || self.config.sets.iter().any(|set| set.id == expected.id)
                || store
                    .entries
                    .iter()
                    .any(|stage| stage.set.id == expected.id)
            {
                return Err(stale());
            }
        } else if !self.config.sets.iter().any(|set| set.id == expected.id) {
            // Orphan setup confirmation requires its nonce-bound public API;
            // discarding PendingSyncCreation must not bypass that identity check.
            return Err(stale());
        }
        if let Some(index) = store.entries.iter().position(|stage| {
            stage.original_unconfirmed.as_ref() == Some(expected)
                && stage.set.account_id.as_deref() == Some(account_id)
        }) {
            return self
                .finish_creation(&client, &state, &mut store, index)
                .await;
        }
        let intent = store
            .offline
            .iter()
            .find(|intent| intent.set.id == expected.id)
            .cloned();
        if let Some(intent) = &intent {
            if !same_offline(&intent.set, expected) {
                return Err(stale());
            }
        } else if expected.resource_creation_pending {
            return Err(Error::Centeral("This new folder's creation intent is unavailable. Its files and unconfirmed configuration are kept. Remove only this local configuration and use Create new sync space to start a new reviewed setup.".into()));
        }
        let current = self.config.sets.iter().find(|set| set.id == expected.id);
        if current.is_some_and(|current| current != expected)
            || (current.is_none() && intent.is_none())
        {
            return Err(stale());
        }
        let root = storage::directory(&expected.local_root, false)?;
        self.check_private_storage_overlap(&expected.local_root, &root)?;
        self.check_root_ownership(&expected.local_root, &root, Some(&expected.id))?;
        self.check_pending_root_ownership(&expected.local_root, &root, Some(&expected.id))?;
        if let Some(intent) = &intent {
            if intent.root != RootIdentity::of(&root)?
                || intent.ancestry != ancestry(&expected.local_root, &root)?
            {
                return Err(stale());
            }
        } else {
            // Missing historical intent is never converted into create authority.
            let mut confirmed = expected.clone();
            confirmed.account_id = Some(account_id.into());
            confirmed.resource_creation_pending = false;
            let bundle =
                sync_access::inspect_sync_bundle(&client, &confirmed, confirmed.mode).await?;
            store.entries.push(Stage {
                nonce: new_nonce(),
                origin: Origin::AttachExisting,
                initial_bundle: Some(bundle),
                set: confirmed,
                root: RootIdentity::of(&root)?,
                ancestry: ancestry(&expected.local_root, &root)?,
                phase: Phase::Prepared,
                original_unconfirmed: Some(expected.clone()),
            });
            save_for(&state, &store, self.application_id())?;
            let index = store.entries.len() - 1;
            return self
                .finish_creation(&client, &state, &mut store, index)
                .await;
        }
        check_groups(&client, account_id, &expected.group_ids).await?;
        let mut set = expected.clone();
        set.account_id = Some(account_id.into());
        set.resource_creation_pending = true;
        store.entries.push(Stage {
            nonce: new_nonce(),
            origin: Origin::Create,
            initial_bundle: None,
            set,
            root: RootIdentity::of(&root)?,
            ancestry: ancestry(&expected.local_root, &root)?,
            phase: Phase::Prepared,
            original_unconfirmed: Some(expected.clone()),
        });
        save_for(&state, &store, self.application_id())?;
        let index = store.entries.len() - 1;
        self.finish_creation(&client, &state, &mut store, index)
            .await
    }

    pub async fn retry_creation(&mut self, expected: &PendingSyncCreation) -> Result<SyncSet> {
        let account = expected
            .set
            .account_id
            .as_deref()
            .ok_or(Error::UnconfirmedAccount)?;
        let client = self.checked_client(account).await?;
        let _lock = self.lock_for_mutation()?;
        let state = state_existing(self)?.ok_or_else(stale)?;
        let mut store = load_for(&state, self.application_id())?;
        let index = exact_index(&store, expected)?;
        self.finish_creation(&client, &state, &mut store, index)
            .await
    }

    /// Cancels only private setup. Offline confirmation restores its original
    /// unconfirmed attachment; files and already-created Provider resources stay.
    pub async fn cancel_creation(&mut self, expected: &PendingSyncCreation) -> Result<()> {
        if expected.requires_account_confirmation() {
            let _lock = self.lock_for_mutation()?;
            let state = state_existing(self)?.ok_or_else(stale)?;
            let mut store = load_for(&state, self.application_id())?;
            let index = store
                .offline
                .iter()
                .position(|intent| {
                    PendingSyncCreation {
                        nonce: intent.nonce.clone(),
                        set: intent.set.clone(),
                        restores_unconfirmed: true,
                        ready_for_sharing: false,
                    } == *expected
                })
                .ok_or_else(stale)?;
            let intent = &store.offline[index];
            if store
                .entries
                .iter()
                .any(|stage| stage.set.id == intent.set.id)
                || self.config.sets.iter().any(|set| set.id == intent.set.id)
            {
                return Err(stale());
            }
            let root = storage::directory(&intent.set.local_root, false)?;
            if RootIdentity::of(&root)? != intent.root
                || ancestry(&intent.set.local_root, &root)? != intent.ancestry
            {
                return Err(stale());
            }
            store.offline.remove(index);
            return save_for(&state, &store, self.application_id());
        }
        let account = expected
            .set
            .account_id
            .as_deref()
            .ok_or(Error::UnconfirmedAccount)?;
        let _client = self.checked_client(account).await?;
        let _lock = self.lock_for_mutation()?;
        let state = state_existing(self)?.ok_or_else(stale)?;
        let mut store = load_for(&state, self.application_id())?;
        let index = exact_index(&store, expected)?;
        let stage = store.entries[index].clone();
        let root = storage::directory(&stage.set.local_root, false)?;
        if RootIdentity::of(&root)? != stage.root
            || ancestry(&stage.set.local_root, &root)? != stage.ancestry
        {
            return Err(stale());
        }
        if matches!(stage.phase, Phase::Prepared | Phase::Cancelling)
            && let Some(original) = &stage.original_unconfirmed
            && let Some(current) = self.config.sets.iter().find(|set| set.id == original.id)
            && same_offline(current, original)
        {
            // Before hiding, or after restoration committed, only our obsolete
            // setup record remains. Keep the current row's scheduling/progress
            // bytes and the durable offline intent; never restore an old copy.
            self.check_private_storage_overlap(&original.local_root, &root)?;
            self.check_root_ownership(&original.local_root, &root, Some(&original.id))?;
            self.check_pending_root_ownership(&original.local_root, &root, Some(&original.id))?;
            let mut cancelled = store.clone();
            cancelled.entries.remove(index);
            save_for(&state, &cancelled, self.application_id())?;
            return Ok(());
        }
        if let Some(current) = self.config.sets.iter().find(|set| set.id == stage.set.id) {
            if !matches!(stage.phase, Phase::Prepared | Phase::Cancelling) {
                return Err(published());
            }
            if stage.original_unconfirmed.as_ref() != Some(current) {
                return Err(stale());
            }
        }
        if let Some(original) = &stage.original_unconfirmed {
            let root = storage::directory(&original.local_root, false)?;
            if RootIdentity::of(&root)? != stage.root
                || ancestry(&original.local_root, &root)? != stage.ancestry
            {
                return Err(stale());
            }
            self.check_private_storage_overlap(&original.local_root, &root)?;
            self.check_root_ownership(&original.local_root, &root, Some(&original.id))?;
            self.check_pending_root_ownership(&original.local_root, &root, Some(&original.id))?;
            store.entries[index].phase = Phase::Cancelling;
            save_for(&state, &store, self.application_id())?;
            if !self.config.sets.iter().any(|set| set.id == original.id) {
                self.config.sets.push(original.clone());
                self.persist_config()?;
            }
        }
        store.entries.remove(index);
        #[cfg(test)]
        publication_cleanup_fault::before_write(&state)?;
        save_for(&state, &store, self.application_id())
    }

    // Caller holds operation.lock. No new logical actor or detached task is created.
    async fn finish_creation(
        &mut self,
        client: &Client,
        state: &Dir,
        store: &mut Store,
        index: usize,
    ) -> Result<SyncSet> {
        let stage = store.entries[index].clone();
        if stage.phase == Phase::Cancelling {
            return Err(Error::Centeral("This setup is being cancelled. Use Cancel again to finish restoring its original unconfirmed folder.".into()));
        }
        let root = storage::directory(&stage.set.local_root, false)?;
        if RootIdentity::of(&root)? != stage.root
            || ancestry(&stage.set.local_root, &root)? != stage.ancestry
        {
            return Err(stale());
        }
        self.check_private_storage_overlap(&stage.set.local_root, &root)?;
        self.check_root_ownership(&stage.set.local_root, &root, Some(&stage.set.id))?;
        self.check_pending_root_ownership(&stage.set.local_root, &root, Some(&stage.set.id))?;
        if let Some(current) = self.config.sets.iter().find(|set| set.id == stage.set.id) {
            if stage.phase == Phase::Publishing && same_publication_binding(current, &stage.set) {
                // This retires only our redundant setup metadata. An older
                // client's identical remove/recreate cannot be proven apart;
                // the current attachment, grants and all data remain untouched.
                let completed = current.clone();
                complete_metadata(state, store, index, self.application_id())?;
                return Ok(completed);
            }
            if stage.phase != Phase::Prepared
                || stage.original_unconfirmed.as_ref() != Some(current)
            {
                return Err(stale());
            }
        } else if stage.phase == Phase::Publishing {
            // Absence could be a failed commit or a deliberate old-client
            // removal. Never recreate a row automatically from this ambiguity.
            return Err(Error::Centeral("This folder's publication was interrupted or its active attachment was removed. Cancel the retained setup to resolve it; Retry will not recreate a missing attachment.".into()));
        } else if stage.phase == Phase::Prepared {
            // A prior attempt may have committed the hide before persisting Hidden.
            // Absence is only accepted for this exact durable prepared identity.
        }
        if stage.phase == Phase::Prepared {
            self.config.sets.retain(|set| set.id != stage.set.id);
            self.persist_config()?;
            store.entries[index].phase = Phase::Hidden;
            save_for(state, store, self.application_id())?;
        }
        // Old workers acquire the same nonblocking file lock, reload the array,
        // and cannot find this ID after the durable hide. No active row is recreated.
        super::register_for(client, self.application_display_name()).await?;
        if let Some(initial) = &stage.initial_bundle {
            let identities =
                sync_access::bundle_identities(self.application_id(), &stage.set.id, initial)?;
            let mut journal = super::sync_bundle_journal::BundleJournal::open_for(
                state,
                &stage.set,
                self.application_id(),
            )?;
            journal.record_bundle(state, &identities)?;
        }
        let bundle = sync_access::ensure_sync_bundle(client, &stage.set, state).await?;
        store.entries[index].phase = Phase::Ready;
        save_for(state, store, self.application_id())?;
        // Legacy background clients auto-share configured groups. Do not expose
        // this row until the new explicit sharing review has established all grants.
        if stage.set.mode.publishes() {
            sync_access::require_configured_group_shares(client, &stage.set, &bundle).await?;
        }
        let current_root = storage::directory(&stage.set.local_root, false)?;
        if RootIdentity::of(&current_root)? != stage.root
            || ancestry(&stage.set.local_root, &current_root)? != stage.ancestry
        {
            return Err(stale());
        }
        self.reload_config()?;
        if self.config.sets.iter().any(|set| set.id == stage.set.id) {
            return Err(stale());
        }
        self.check_root_ownership(&stage.set.local_root, &current_root, None)?;
        // Distinguish a fully reviewed publication intent from Ready, which may
        // still be awaiting explicit group grants. Persist before the config row.
        store.entries[index].phase = Phase::Publishing;
        save_for(state, store, self.application_id())?;
        let mut completed = stage.set;
        completed.resource_creation_pending = false;
        if completed.mode != SyncMode::SendReceive {
            self.config.sets_version = 2;
        }
        self.config.sets.push(completed.clone());
        self.persist_config()?;
        complete_metadata(state, store, index, self.application_id())?;
        Ok(completed)
    }
}

async fn check_groups(client: &Client, account: &str, groups: &[String]) -> Result<()> {
    if groups.is_empty() {
        return Ok(());
    }
    let available = client.groups().await.map_err(centeral_error)?;
    if !groups.iter().all(|id| {
        available
            .iter()
            .any(|group| group.id == *id && can_share_new_space(group, account))
    }) {
        return Err(Error::Centeral("Sharing a new sync space requires group admin access. Deselect unsupported groups, or cancel and refresh groups before trying again.".into()));
    }
    Ok(())
}

#[cfg(test)]
/// One state-bound fault for publication and restored-row metadata cleanup.
/// The historical module/message name is retained for existing regression callers.
pub(crate) mod publication_cleanup_fault {
    use super::*;
    use std::cell::RefCell;

    pub(crate) const MESSAGE: &str = "injected pending-publication cleanup write failure";
    struct State {
        identity: RootIdentity,
        pending: bool,
        hits: usize,
    }
    thread_local! { static FAILURE: RefCell<Option<State>> = const { RefCell::new(None) }; }
    pub(crate) struct Failure;
    impl Failure {
        /// Bound to one owned state directory on a current-thread test runtime.
        pub(crate) fn start(state: &Dir) -> Result<Self> {
            let identity = RootIdentity::of(state)?;
            FAILURE.with(|value| {
                let mut value = value.borrow_mut();
                assert!(
                    value.is_none(),
                    "pending-publication failure already active"
                );
                *value = Some(State {
                    identity,
                    pending: true,
                    hits: 0,
                });
            });
            Ok(Self)
        }
        pub(crate) fn hits(&self) -> usize {
            FAILURE.with(|value| value.borrow().as_ref().expect("active failure").hits)
        }
    }
    impl Drop for Failure {
        fn drop(&mut self) {
            FAILURE.with(|value| *value.borrow_mut() = None);
        }
    }
    pub(super) fn before_write(state: &Dir) -> Result<()> {
        let identity = RootIdentity::of(state)?;
        FAILURE.with(|value| {
            let mut value = value.borrow_mut();
            if let Some(failure) = value.as_mut()
                && failure.pending
                && failure.identity == identity
            {
                failure.pending = false;
                failure.hits += 1;
                return Err(std::io::Error::other(MESSAGE).into());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    fn offline(root: PathBuf) -> SyncSet {
        serde_json::from_value(serde_json::json!({
            "id": "ab".repeat(16), "name": "Owned offline folder", "local_root": root,
            "account_id": null, "mode": "send_receive", "resource_creation_pending": true
        }))
        .unwrap()
    }

    // This is the old on-disk shape: its decoder ignores the two additive fields
    // and its encoder drops them. It must still read the unrelated active list.
    #[derive(Serialize, Deserialize)]
    struct LegacyConfig {
        device_id: String,
        sets: Vec<LegacySet>,
    }
    #[derive(Serialize, Deserialize)]
    struct LegacySet {
        id: String,
        name: String,
        local_root: PathBuf,
        #[serde(default)]
        account_id: Option<String>,
        #[serde(default)]
        group_ids: Vec<String>,
        #[serde(default = "super::super::enabled")]
        enabled: bool,
        #[serde(default)]
        last_sync_ms: Option<u64>,
        #[serde(default)]
        preserved_copies: Vec<String>,
    }

    #[test]
    fn interrupted_offline_detach_does_not_reappear_after_reopen() {
        use std::fs;

        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        let config = root.join("config");
        let chosen = root.join("chosen");
        let moved = root.join("moved");
        let contents = b"original offline attachment";
        fs::create_dir(&chosen).unwrap();
        fs::write(chosen.join("keep.txt"), contents).unwrap();

        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let saved = engine.add_set("Archive", chosen.clone(), vec![]).unwrap();
        assert_eq!(engine.sets(), std::slice::from_ref(&saved));
        assert!(engine.pending_creations().unwrap().is_empty());
        let state = state_existing(&engine).unwrap().unwrap();
        let before = load(&state).unwrap();
        assert_eq!(before.offline.len(), 1);
        assert_eq!(before.offline[0].set, saved);

        // This never-synced attachment has no baseline. An owned directory at
        // its baseline filename stops detach at the first postcommit cleanup.
        let baseline_name = format!("{}.json", saved.id);
        let blocker = config.join("state").join(&baseline_name);
        fs::create_dir(&blocker).unwrap();
        let error = engine.remove_set(&saved.id).unwrap_err();
        assert!(
            matches!(&error, Error::UnsafePath(name) if name == &baseline_name),
            "{error:?}"
        );
        let config_bytes = fs::read(config.join("config.json")).unwrap();
        let persisted: Config = serde_json::from_slice(&config_bytes).unwrap();
        assert!(persisted.sets.is_empty());
        let interrupted = load(&state).unwrap();
        assert!(
            interrupted
                .offline
                .iter()
                .any(|intent| { intent.set == saved && intent.nonce == before.offline[0].nonce })
        );
        drop(state);
        drop(engine);

        fs::rename(&chosen, &moved).unwrap();
        let mut reopened = SyncEngine::open(config.clone()).unwrap();
        assert!(reopened.sets().is_empty());
        assert!(!chosen.try_exists().unwrap());
        assert_eq!(fs::read(moved.join("keep.txt")).unwrap(), contents);
        let pending = reopened.pending_creations().unwrap();
        assert!(
            pending.is_empty(),
            "detached attachment reappeared: {pending:?}"
        );
        assert!(!chosen.try_exists().unwrap());

        // Return the same directory so a lingering reservation on its original
        // identity would also prevent the user from attaching it again.
        fs::rename(&moved, &chosen).unwrap();
        let attached = reopened
            .add_set("Archive again", chosen.clone(), vec![])
            .unwrap();
        assert_ne!(attached.id, saved.id);
        assert_eq!(attached.local_root, chosen);
        // A problem cleaning the old ID must not block saving a fresh attachment.
        fs::remove_dir(&blocker).unwrap();
        drop(reopened);
        let reopened = SyncEngine::open(config).unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&attached));
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(fs::read(chosen.join("keep.txt")).unwrap(), contents);
    }

    #[test]
    fn offline_creation_orphan_is_listed_with_its_original_nonce_after_reopen() {
        use std::fs;

        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        let config = root.join("config");
        let chosen = root.join("chosen");
        fs::create_dir(&chosen).unwrap();
        fs::write(chosen.join("keep.txt"), b"unpublished attachment").unwrap();
        let set = offline(chosen.clone());
        let nonce = {
            let engine = SyncEngine::open(config.clone()).unwrap();
            let _lock = storage::lock(&engine.config_root).unwrap();
            let folder = storage::directory(&chosen, false).unwrap();
            // Stop at the actual creation boundary before publishing a config row.
            engine.record_offline_creation(&set, &folder).unwrap();
            let state = state_existing(&engine).unwrap().unwrap();
            let store = load(&state).unwrap();
            assert_eq!(store.offline.len(), 1);
            assert_eq!(store.offline[0].set, set);
            store.offline[0].nonce.clone()
        };

        let reopened = SyncEngine::open(config).unwrap();
        assert!(reopened.sets().is_empty());
        let pending = reopened.pending_creations().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].set, set);
        assert_eq!(pending[0].nonce, nonce);
        assert!(pending[0].requires_account_confirmation());
        assert!(pending[0].restores_unconfirmed_attachment());
        assert!(!pending[0].ready_for_sharing());
        assert_eq!(
            fs::read(chosen.join("keep.txt")).unwrap(),
            b"unpublished attachment"
        );
    }

    #[test]
    fn offline_intent_survives_actual_legacy_serde_rewrite_and_orphan_is_visible() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let folder = temp.path().join("folder");
        let mut engine = SyncEngine::open(config).unwrap();
        let root = storage::directory(&folder, true).unwrap();
        let set = offline(folder);
        let _lock = storage::lock(&engine.config_root).unwrap();
        engine.record_offline_creation(&set, &root).unwrap();
        let state = state_existing(&engine).unwrap().unwrap();
        let intent_before = state.read(FILE).unwrap();
        engine.record_offline_creation(&set, &root).unwrap();
        assert_eq!(state.read(FILE).unwrap(), intent_before);
        engine.config.sets.push(set.clone());
        engine.persist_config().unwrap();
        let legacy: LegacyConfig =
            serde_json::from_slice(&engine.config_root.read("config.json").unwrap()).unwrap();
        storage::atomic_write(
            &engine.config_root,
            "config.json",
            &serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        engine.reload_config().unwrap();
        assert!(!engine.config.sets[0].resource_creation_pending);
        assert!(same_offline(&engine.config.sets[0], &set));
        assert!(engine.pending_creations().unwrap().is_empty());
        assert_eq!(state.read(FILE).unwrap(), intent_before);
        // The orphan-before-publication crash boundary remains discoverable.
        engine.config.sets.clear();
        engine.persist_config().unwrap();
        let pending = engine.pending_creations().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].set, set);
        assert!(pending[0].requires_account_confirmation());
        assert!(pending[0].restores_unconfirmed_attachment());
        assert!(!pending[0].ready_for_sharing());
        assert_eq!(state.read(FILE).unwrap(), intent_before);
    }

    #[test]
    fn offline_send_only_intent_retains_mode_when_the_creation_flag_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let engine = SyncEngine::open(temp.path().join("config")).unwrap();
        let folder = temp.path().join("folder");
        let root = storage::directory(&folder, true).unwrap();
        let mut set = offline(folder);
        set.mode = SyncMode::SendOnly;
        let _lock = storage::lock(&engine.config_root).unwrap();
        engine.record_offline_creation(&set, &root).unwrap();
        let state = state_existing(&engine).unwrap().unwrap();
        let before = state.read(FILE).unwrap();
        let reopened = load(&state).unwrap();
        assert_eq!(reopened.offline[0].set.mode, SyncMode::SendOnly);
        let mut wire = serde_json::to_value(&set).unwrap();
        wire.as_object_mut()
            .unwrap()
            .remove("resource_creation_pending");
        let mut stripped: SyncSet = serde_json::from_value(wire).unwrap();
        assert!(!stripped.resource_creation_pending);
        assert_eq!(stripped.mode, SyncMode::SendOnly);
        assert!(same_offline(&reopened.offline[0].set, &stripped));
        stripped.mode = SyncMode::SendReceive;
        assert!(!same_offline(&reopened.offline[0].set, &stripped));
        set.mode = SyncMode::ReceiveOnly;
        assert!(engine.record_offline_creation(&set, &root).is_err());
        assert_eq!(state.read(FILE).unwrap(), before);
    }

    #[test]
    fn disabled_unconfirmed_snapshot_and_progress_are_preserved_in_staged_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let root = storage::directory(temp.path(), false).unwrap();
        let mut original = offline(temp.path().to_owned());
        original.enabled = false;
        original.last_sync_ms = Some(7);
        original.preserved_copies = vec![".centeralsync-preserved-owned/file".into()];
        original.resource_creation_pending = false;
        let mut confirmed = original.clone();
        confirmed.account_id = Some("cd".repeat(32));
        confirmed.resource_creation_pending = true;
        let stage = Stage {
            nonce: new_nonce(),
            origin: Origin::Create,
            initial_bundle: None,
            set: confirmed.clone(),
            root: RootIdentity::of(&root).unwrap(),
            ancestry: ancestry(temp.path(), &root).unwrap(),
            phase: Phase::Prepared,
            original_unconfirmed: Some(original.clone()),
        };
        let mut store = Store::default();
        store.entries.push(stage);
        save(&root, &store).unwrap();
        let saved = load(&root).unwrap();
        assert_eq!(saved.entries[0].set, confirmed);
        assert_eq!(saved.entries[0].original_unconfirmed, Some(original));
        let mut invalid_fresh = saved.clone();
        invalid_fresh.entries[0].original_unconfirmed = None;
        invalid_fresh.entries[0].phase = Phase::Hidden;
        assert!(validate(&invalid_fresh, APP_ID).is_err());
    }

    #[test]
    fn precommit_offline_detach_preserves_the_row_and_nonce_through_an_edit() {
        use std::fs;

        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        let config = root.join("config");
        let folder = root.join("archive");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("keep.txt"), b"owned archive").unwrap();

        let mut writer = SyncEngine::open(config.clone()).unwrap();
        let saved = writer.add_set("Archive", folder.clone(), vec![]).unwrap();
        let state = state_existing(&writer).unwrap().unwrap();
        let original = load(&state).unwrap().offline;
        assert_eq!(original.len(), 1);
        assert_eq!(original[0].set, saved);
        {
            let _lock = storage::lock(&writer.config_root).unwrap();
            assert!(writer.prepare_offline_detach(&saved.id).unwrap());
            // End the operation before removing the row from the configuration.
        }
        drop(writer);

        let mut reopened = SyncEngine::open(config.clone()).unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&saved));
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(load(&state).unwrap().offline, original);
        reopened.set_enabled_expected(&saved, false).unwrap();
        drop(reopened);

        let reopened = SyncEngine::open(config).unwrap();
        let mut edited = saved;
        edited.enabled = false;
        assert_eq!(reopened.sets(), std::slice::from_ref(&edited));
        assert!(reopened.pending_creations().unwrap().is_empty());
        let intents = load(&state).unwrap().offline;
        assert_eq!(intents.len(), 1);
        assert_eq!(intents[0].nonce, original[0].nonce);
        assert!(same_offline(&intents[0].set, &edited));
        assert_eq!(fs::read(folder.join("keep.txt")).unwrap(), b"owned archive");
    }

    #[test]
    fn superseded_offline_detach_preserves_the_new_pending_nonce_for_the_same_id() {
        use std::fs;

        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        let config = root.join("config");
        let folder = root.join("archive");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("keep.txt"), b"same folder").unwrap();
        let mut writer = SyncEngine::open(config.clone()).unwrap();
        let saved = writer.add_set("Archive", folder.clone(), vec![]).unwrap();
        let reader = SyncEngine::open(config.clone()).unwrap();
        let state = state_existing(&writer).unwrap().unwrap();
        let successor = {
            let _lock = storage::lock(&writer.config_root).unwrap();
            let original = load(&state).unwrap().offline;
            assert_eq!(original.len(), 1);
            assert_eq!(original[0].set, saved);
            assert!(writer.prepare_offline_detach(&saved.id).unwrap());
            assert!(reader.pending_creations().unwrap().is_empty());

            writer.config.sets.retain(|set| set.id != saved.id);
            writer.persist_config().unwrap();
            let bytes = fs::read(config.join("config.json")).unwrap();
            let committed: Config = serde_json::from_slice(&bytes).unwrap();
            assert!(committed.sets.is_empty());
            // An already-open native reader can list while the writer owns the
            // lock. The exact committed intent is hidden but still on disk.
            assert!(reader.pending_creations().unwrap().is_empty());
            assert_eq!(load(&state).unwrap().offline, original);

            // Model an older writer finishing intent cleanup and starting a new
            // setup for the same ID. Both writes use the real intent APIs.
            writer.clear_creation_metadata(&saved.id).unwrap();
            let dir = storage::directory(&folder, false).unwrap();
            writer.record_offline_creation(&saved, &dir).unwrap();
            let current = load(&state).unwrap().offline;
            assert_eq!(current.len(), 1);
            assert_eq!(current[0].set, original[0].set);
            assert_ne!(current[0].nonce, original[0].nonce);
            let pending = reader.pending_creations().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].set, saved);
            assert_eq!(pending[0].nonce, current[0].nonce);
            assert!(pending[0].requires_account_confirmation());
            pending.into_iter().next().unwrap()
        };
        drop(reader);
        drop(writer);

        let mut reopened = SyncEngine::open(config.clone()).unwrap();
        assert!(reopened.sets().is_empty());
        assert_eq!(
            reopened.pending_creations().unwrap(),
            vec![successor.clone()]
        );
        // This ordinary mutation runs recovery with the stale detach record present.
        let other = reopened
            .add_set("Other", root.join("other"), vec![])
            .unwrap();
        drop(reopened);
        let reopened = SyncEngine::open(config).unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&other));
        assert_eq!(reopened.pending_creations().unwrap(), vec![successor]);
        assert_eq!(fs::read(folder.join("keep.txt")).unwrap(), b"same folder");
    }

    #[test]
    fn pending_reservations_compare_real_parent_child_directory_identities() {
        let temp = tempfile::tempdir().unwrap();
        let engine = SyncEngine::open(temp.path().join("config")).unwrap();
        let parent = temp.path().join("owned");
        let child = parent.join("child");
        let child_dir = storage::directory(&child, true).unwrap();
        let mut set = offline(child.clone());
        set.account_id = Some("cd".repeat(32));
        let state = state_for_write(&engine).unwrap();
        let mut store = Store::default();
        store.entries.push(Stage {
            nonce: new_nonce(),
            origin: Origin::Create,
            initial_bundle: None,
            set: set.clone(),
            root: RootIdentity::of(&child_dir).unwrap(),
            ancestry: ancestry(&child, &child_dir).unwrap(),
            phase: Phase::Hidden,
            original_unconfirmed: None,
        });
        save(&state, &store).unwrap();
        let parent_dir = storage::directory(&parent, false).unwrap();
        assert!(
            engine
                .check_pending_root_ownership(&parent, &parent_dir, None)
                .is_err()
        );
        let nested = child.join("nested");
        let nested_dir = storage::directory(&nested, true).unwrap();
        assert!(
            engine
                .check_pending_root_ownership(&nested, &nested_dir, None)
                .is_err()
        );
        assert!(
            engine
                .check_pending_root_ownership(&child, &child_dir, Some(&set.id))
                .is_ok()
        );
        let sibling = parent.join("sibling");
        let sibling_dir = storage::directory(&sibling, true).unwrap();
        assert!(
            engine
                .check_pending_root_ownership(&sibling, &sibling_dir, None)
                .is_ok()
        );
    }

    #[test]
    fn pending_nonce_survives_restart_and_rejects_an_identical_recreated_setup() {
        let temp = tempfile::tempdir().unwrap();
        let root = storage::directory(temp.path(), false).unwrap();
        let mut set = offline(temp.path().to_owned());
        set.account_id = Some("cd".repeat(32));
        let mut store = Store::default();
        store.entries.push(Stage {
            nonce: "01".repeat(16),
            origin: Origin::Create,
            initial_bundle: None,
            set,
            root: RootIdentity::of(&root).unwrap(),
            ancestry: ancestry(temp.path(), &root).unwrap(),
            phase: Phase::Ready,
            original_unconfirmed: None,
        });
        let original = store.entries[0].public();
        save(&root, &store).unwrap();
        let mut reopened = load(&root).unwrap();
        assert_eq!(reopened.entries[0].public(), original);
        assert_eq!(exact_index(&reopened, &original).unwrap(), 0);
        reopened.entries[0].nonce = "02".repeat(16);
        save(&root, &reopened).unwrap();
        let recreated = load(&root).unwrap();
        assert_eq!(recreated.entries[0].set, original.set);
        assert!(exact_index(&recreated, &original).is_err());
        assert_eq!(
            exact_index(&recreated, &recreated.entries[0].public()).unwrap(),
            0
        );
        let before = root.read(FILE).unwrap();
        let mut malformed = recreated;
        malformed.entries[0].nonce = "NOT-A-VALID-NONCE".into();
        assert!(save(&root, &malformed).is_err());
        assert_eq!(root.read(FILE).unwrap(), before);
    }

    #[cfg(unix)]
    fn wait_marker(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "owned worker marker timed out: {}",
                path.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Helper invocation only. This reproduces the old worker's actual file-lock,
    /// legacy array decode and fresh lookup sequence, not an old binary runtime.
    #[cfg(unix)]
    #[test]
    fn legacy_worker_child() {
        let Some(config) = std::env::var_os("CENTERALSYNC_OWNED_LEGACY_CONFIG") else {
            return;
        };
        let config = PathBuf::from(config);
        let root = storage::directory(&config, false).unwrap();
        let captured: LegacyConfig =
            serde_json::from_slice(&root.read("config.json").unwrap()).unwrap();
        let id = captured.sets[0].id.clone();
        root.write("captured", b"captured").unwrap();
        assert!(
            storage::lock(&root).is_err(),
            "same operation lock was not held by the parent"
        );
        root.write("busy", b"busy").unwrap();
        wait_marker(&config.join("continue"));
        let _lock = storage::lock(&root).unwrap();
        let current: LegacyConfig =
            serde_json::from_slice(&root.read("config.json").unwrap()).unwrap();
        assert!(
            !current.sets.iter().any(|set| set.id == id),
            "captured unconfirmed row was recreated after the hide"
        );
        root.write("fresh-lookup-rejected", id.as_bytes()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn captured_legacy_worker_observes_busy_then_reloads_after_durable_hide() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        let set = engine
            .add_set("Owned offline", temp.path().join("folder"), Vec::new())
            .unwrap();
        let mut lock = Some(storage::lock(&engine.config_root).unwrap());
        let mut worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sync_creation::tests::legacy_worker_child",
                "--nocapture",
            ])
            .env("CENTERALSYNC_OWNED_LEGACY_CONFIG", &config)
            .spawn()
            .unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_marker(&config.join("captured"));
            wait_marker(&config.join("busy"));
            engine.reload_config().unwrap();
            assert_eq!(engine.config.sets[0], set);
            engine.config.sets.retain(|current| current.id != set.id);
            engine.persist_config().unwrap();
        }));
        drop(lock.take());
        let continue_result = engine.config_root.write("continue", b"continue");
        let status = worker.wait();
        if let Err(error) = outcome {
            std::panic::resume_unwind(error);
        }
        continue_result.unwrap();
        let status = status.unwrap();
        assert!(
            status.success(),
            "owned legacy sequence worker failed: {status}"
        );
        assert_eq!(
            engine.config_root.read("fresh-lookup-rejected").unwrap(),
            set.id.as_bytes()
        );
        let legacy: LegacyConfig =
            serde_json::from_slice(&engine.config_root.read("config.json").unwrap()).unwrap();
        assert!(legacy.sets.is_empty());
    }
}
