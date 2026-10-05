//! Reusable synchronization engine for CenteralSync desktop and mobile clients.

#![forbid(unsafe_code)]

mod storage;

use cap_std::fs::Dir;
use centeral_sdk::Client;
use centeral_sdk::protocol::{GroupRecord, ResourceKind};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

pub const APP_ID: &str = "com.smallthingz.centeralsync";
const MANIFEST_KEY: &str = "manifest";
const MAX_ENTRY_RECORD_BYTES: usize = 16 * 1024;
const CHUNK_SIZE: usize = 32 * 1024;
const LEGACY_CHUNK_SIZE: u64 = 512 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Centeral is not running or this device is not signed in")]
    CenteralUnavailable,
    #[error("Centeral rejected the operation: {0}")]
    Centeral(String),
    #[error("sync space does not exist: {0}")]
    UnknownSet(String),
    #[error("unsafe relative path received: {0}")]
    UnsafePath(String),
    #[error("{message}; prior contents retained at {location} for review and restoration")]
    Preserved { message: String, location: String },
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid synchronization state: {0}")]
    State(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub content_hash: String,
    pub size: u64,
    pub modified_ms: u64,
    pub deleted: bool,
    pub origin: String,
    #[serde(default = "one_chunk")]
    pub chunks: u32,
    /// Absent for legacy path-addressed objects. New objects are immutable and
    /// include their chunk size so desktop and Android uploads cannot collide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_key: Option<String>,
}

fn one_chunk() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSet {
    pub id: String,
    pub name: String,
    pub local_root: PathBuf,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub last_sync_ms: Option<u64>,
    #[serde(default)]
    pub preserved_copies: Vec<String>,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableSet {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub uploaded: usize,
    pub downloaded: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts: usize,
    pub preserved_local: Vec<String>,
}

impl SyncReport {
    pub fn changed(&self) -> usize {
        self.uploaded + self.downloaded + self.deleted_local + self.deleted_remote
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Config {
    device_id: String,
    #[serde(default)]
    sets: Vec<SyncSet>,
}

#[derive(Serialize, Deserialize)]
struct EntryRecord {
    path: String,
    entry: ManifestEntry,
}

pub struct SyncEngine {
    config_root: Dir,
    config: Config,
    endpoint_path: Option<PathBuf>,
}

impl SyncEngine {
    pub fn open_default() -> Result<Self> {
        let root = ProjectDirs::from("com", "SmallThingz", "CenteralSync")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".centeralsync"));
        Self::open(root)
    }

    pub fn open(config_dir: PathBuf) -> Result<Self> {
        Self::open_inner(config_dir, None)
    }

    /// Opens an engine against an explicit Centeral endpoint, primarily for
    /// embedded clients and end-to-end tests.
    pub fn open_with_endpoint(config_dir: PathBuf, endpoint_path: PathBuf) -> Result<Self> {
        Self::open_inner(config_dir, Some(endpoint_path))
    }

    fn open_inner(config_dir: PathBuf, endpoint_path: Option<PathBuf>) -> Result<Self> {
        let config_root = storage::directory(&config_dir, true)?;
        let bytes = storage::read_optional(&config_root, "config.json")?;
        let config = if let Some(bytes) = bytes {
            serde_json::from_slice(&bytes)?
        } else {
            Config {
                device_id: hex::encode(rand::random::<[u8; 16]>()),
                sets: Vec::new(),
            }
        };
        let engine = Self {
            config_root,
            config,
            endpoint_path,
        };
        validate_config(&engine.config)?;
        if storage::read_optional(&engine.config_root, "config.json")?.is_none() {
            let _lock = storage::lock(&engine.config_root)?;
            // Another process may have initialized the directory meanwhile.
            if let Some(bytes) = storage::read_optional(&engine.config_root, "config.json")? {
                let mut engine = engine;
                engine.config = serde_json::from_slice(&bytes)?;
                validate_config(&engine.config)?;
                return Ok(engine);
            }
            engine.persist_config()?;
        }
        Ok(engine)
    }

    pub fn sets(&self) -> &[SyncSet] {
        &self.config.sets
    }

    pub fn add_set(
        &mut self,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        let id = hex::encode(rand::random::<[u8; 16]>());
        self.attach_set(id, name, local_root, group_ids)
    }

    pub fn attach_set(
        &mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        local_root: PathBuf,
        group_ids: Vec<String>,
    ) -> Result<SyncSet> {
        let id = id.into();
        validate_id(&id)?;
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        storage::directory(&local_root, true)?;
        if let Some(existing) = self.config.sets.iter().find(|set| set.id == id) {
            return Ok(existing.clone());
        }
        let name = name.into();
        if name.trim().len() > 240 {
            return Err(Error::Centeral("folder name is too long".into()));
        }
        if self
            .config
            .sets
            .iter()
            .any(|set| set.local_root == local_root)
        {
            return Err(Error::Centeral(
                "this folder is already attached to a sync space".into(),
            ));
        }
        let set = SyncSet {
            id,
            name: fallback_name(&name),
            local_root,
            group_ids,
            enabled: true,
            last_sync_ms: None,
            preserved_copies: Vec::new(),
        };
        self.config.sets.push(set.clone());
        self.persist_config()?;
        Ok(set)
    }

    pub fn remove_set(&mut self, id: &str) -> Result<()> {
        validate_id(id)?;
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        self.config.sets.retain(|set| set.id != id);
        self.persist_config()?;
        storage::remove(&self.state_dir()?, &format!("{id}.json"))
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<()> {
        validate_id(id)?;
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        let set = self
            .config
            .sets
            .iter_mut()
            .find(|set| set.id == id)
            .ok_or_else(|| Error::UnknownSet(id.into()))?;
        set.enabled = enabled;
        self.persist_config()
    }

    pub async fn groups() -> Result<Vec<GroupRecord>> {
        let client = connect().await?;
        client.groups().await.map_err(centeral_error)
    }

    pub async fn available_sets(&self) -> Result<Vec<AvailableSet>> {
        let client = self.connect_client().await?;
        register(&client).await?;
        let attached = self
            .config
            .sets
            .iter()
            .map(|set| set.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut available = BTreeMap::new();
        for resource in client.list_resources().await.map_err(centeral_error)? {
            if resource.key.app_id != APP_ID {
                continue;
            }
            let Some(id) = resource.metadata.get("centeralsync.set_id") else {
                continue;
            };
            validate_id(id)?;
            if attached.contains(id.as_str()) {
                continue;
            }
            available.entry(id.clone()).or_insert_with(|| AvailableSet {
                id: id.clone(),
                name: resource
                    .metadata
                    .get("centeralsync.name")
                    .cloned()
                    .unwrap_or_else(|| "Shared folder".into()),
            });
        }
        Ok(available.into_values().collect())
    }

    pub async fn sync(&mut self, id: &str) -> Result<SyncReport> {
        validate_id(id)?;
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        let index = self
            .config
            .sets
            .iter()
            .position(|set| set.id == id)
            .ok_or_else(|| Error::UnknownSet(id.into()))?;
        let set = self.config.sets[index].clone();
        if !set.enabled {
            return Ok(SyncReport::default());
        }
        let root = storage::directory(&set.local_root, false)?;
        let client = self.connect_client().await?;
        register(&client).await?;
        let files_id = files_resource(&set.id);
        let manifest_id = manifest_resource(&set.id);
        let entries_id = entries_resource(&set.id);
        let metadata = resource_metadata(&set);
        client
            .register_resource(
                &files_id,
                format!("{} files", set.name),
                ResourceKind::Hyperdrive,
                metadata.clone(),
            )
            .await
            .map_err(centeral_error)?;
        client
            .register_resource(
                &manifest_id,
                format!("{} manifest", set.name),
                ResourceKind::KeyValue,
                metadata.clone(),
            )
            .await
            .map_err(centeral_error)?;
        client
            .register_resource(
                &entries_id,
                format!("{} entries", set.name),
                ResourceKind::AppendOnlyLog,
                metadata,
            )
            .await
            .map_err(centeral_error)?;
        reconcile_group_shares(&client, &set, &files_id, &manifest_id, &entries_id).await?;

        let base = self.load_manifest(&set.id)?;
        let mut local = scan_directory(&root, &self.config.device_id)?;
        preserve_unchanged_metadata(&mut local, &base)?;
        let remote =
            read_remote_manifest(&client, &manifest_id, &entries_id, &self.config_root).await?;
        let (mut merged, mut actions, conflicts) = merge_manifests(
            &base,
            &local,
            &remote,
            &self.config.device_id,
            unix_millis(),
        );
        actions.sort_by_key(|action| {
            !matches!(action, Action::DeleteLocal(_) | Action::DeleteRemote(_))
        });
        for (path, entry) in &mut merged.entries {
            let object_key = format!("{}-{CHUNK_SIZE}", entry.content_hash);
            if !entry.deleted
                && remote.entries.get(path) != Some(&*entry)
                && entry.object_key.as_ref() != Some(&object_key)
            {
                entry.object_key = Some(object_key);
                entry.chunks = chunk_count(entry.size, CHUNK_SIZE as u64)?;
            }
        }
        validate_manifest(&merged)?;
        let records = merged
            .entries
            .iter()
            .filter(|(path, entry)| remote.entries.get(*path) != Some(*entry))
            .map(|(path, entry)| {
                let record = serde_json::to_vec(&EntryRecord {
                    path: path.clone(),
                    entry: entry.clone(),
                })?;
                if record.len() > MAX_ENTRY_RECORD_BYTES {
                    return Err(Error::Centeral("manifest entry record is too large".into()));
                }
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut report = SyncReport {
            conflicts,
            ..SyncReport::default()
        };
        let mut metadata_checks = Vec::new();
        for action in actions {
            match action {
                Action::Upload(path) => {
                    let expected = &merged.entries[&path];
                    let mut snapshot =
                        verified_snapshot(&root, &path, expected, &self.config_root)?;
                    upload_file(
                        &client,
                        &files_id,
                        &path,
                        snapshot.file.as_mut().expect("snapshot is open"),
                        expected,
                    )
                    .await?;
                    report.uploaded += 1;
                }
                Action::Download(path, expected_hash) => {
                    let expected = &merged.entries[&path];
                    debug_assert_eq!(expected.content_hash, expected_hash);
                    let result = download_file(
                        &client,
                        &files_id,
                        &path,
                        expected,
                        &root,
                        local.entries.get(&path),
                    )
                    .await;
                    let preserved = match result {
                        Ok(value) => value,
                        Err(error) => return Err(self.record_preservation_error(index, error)),
                    };
                    if let Some(location) = preserved {
                        self.config.sets[index]
                            .preserved_copies
                            .push(location.clone());
                        report.preserved_local.push(location);
                        self.persist_config()?;
                    }
                    report.downloaded += 1;
                }
                Action::VerifyLocal(path) => metadata_checks.push(path),
                Action::DeleteRemote(path) => {
                    // Keep payloads until reference-aware garbage collection is
                    // available: old manifests and concurrent peers may need them.
                    let _ = path;
                    report.deleted_remote += 1;
                }
                Action::DeleteLocal(path) => {
                    let result = preserve_current(&root, &path, local.entries.get(&path));
                    let claim = match result {
                        Ok(value) => value,
                        Err(error) => return Err(self.record_preservation_error(index, error)),
                    };
                    if let Some(claim) = claim {
                        self.config.sets[index]
                            .preserved_copies
                            .push(claim.location.clone());
                        report.preserved_local.push(claim.location);
                        self.persist_config()?;
                    }
                    report.deleted_local += 1;
                }
            }
        }
        for record in records {
            client
                .log_append(&entries_id, record)
                .await
                .map_err(centeral_error)?;
        }
        for path in metadata_checks {
            verify_current(&root, &path, Some(&merged.entries[&path]))?;
        }
        self.save_manifest(&set.id, &merged)?;
        self.config.sets[index].last_sync_ms = Some(unix_millis());
        self.persist_config()?;
        Ok(report)
    }

    fn state_dir(&self) -> Result<Dir> {
        match self.config_root.symlink_metadata("state") {
            Ok(metadata) if !metadata.is_dir() => return Err(Error::UnsafePath("state".into())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.config_root.create_dir("state")?;
            }
            Err(error) => return Err(error.into()),
        }
        use cap_fs_ext::DirExt;
        Ok(self.config_root.open_dir_nofollow("state")?)
    }

    fn load_manifest(&self, id: &str) -> Result<Manifest> {
        validate_id(id)?;
        let manifest = match storage::read_optional(&self.state_dir()?, &format!("{id}.json"))? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Manifest::default(),
        };
        validate_manifest(&manifest)?;
        Ok(manifest)
    }

    fn save_manifest(&self, id: &str, manifest: &Manifest) -> Result<()> {
        validate_id(id)?;
        validate_manifest(manifest)?;
        storage::atomic_write(
            &self.state_dir()?,
            &format!("{id}.json"),
            &serde_json::to_vec_pretty(manifest)?,
        )
    }

    fn persist_config(&self) -> Result<()> {
        storage::atomic_write(
            &self.config_root,
            "config.json",
            &serde_json::to_vec_pretty(&self.config)?,
        )
    }

    fn reload_config(&mut self) -> Result<()> {
        let bytes = storage::read_optional(&self.config_root, "config.json")?
            .ok_or_else(|| Error::Centeral("synchronization configuration disappeared".into()))?;
        let config = serde_json::from_slice(&bytes)?;
        validate_config(&config)?;
        self.config = config;
        Ok(())
    }

    fn record_preservation_error(&mut self, index: usize, error: Error) -> Error {
        if let Error::Preserved { message, location } = error {
            if !self.config.sets[index].preserved_copies.contains(&location) {
                self.config.sets[index]
                    .preserved_copies
                    .push(location.clone());
            }
            let message = match self.persist_config() {
                Ok(()) => message,
                Err(failure) => format!("{message}; cannot persist recovery listing: {failure}"),
            };
            Error::Preserved { message, location }
        } else {
            error
        }
    }

    async fn connect_client(&self) -> Result<Client> {
        match &self.endpoint_path {
            Some(path) => Client::connect_to(APP_ID, path)
                .await
                .map_err(|_| Error::CenteralUnavailable),
            None => connect().await,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Upload(String),
    Download(String, String),
    VerifyLocal(String),
    DeleteRemote(String),
    DeleteLocal(String),
}

fn merge_manifests(
    base: &Manifest,
    local_scan: &Manifest,
    remote: &Manifest,
    local_origin: &str,
    now: u64,
) -> (Manifest, Vec<Action>, usize) {
    let paths = base
        .entries
        .keys()
        .chain(local_scan.entries.keys())
        .chain(remote.entries.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut merged = Manifest::default();
    let mut actions = Vec::new();
    let mut conflicts = 0;
    for path in paths {
        let baseline = base.entries.get(&path);
        let mut local = local_scan.entries.get(&path).cloned();
        if local.is_none() {
            local = baseline.map(|entry| {
                if entry.deleted {
                    entry.clone()
                } else {
                    ManifestEntry {
                        content_hash: String::new(),
                        size: 0,
                        modified_ms: now.max(entry.modified_ms.saturating_add(1)),
                        deleted: true,
                        origin: local_origin.into(),
                        chunks: 0,
                        object_key: None,
                    }
                }
            });
        }
        let remote_entry = remote.entries.get(&path).cloned();
        let local_changed = local.as_ref() != baseline;
        let remote_changed = remote_entry.as_ref() != baseline && remote_entry.is_some();
        let winner = match (local_changed, remote_changed) {
            (true, true) => {
                if local != remote_entry {
                    conflicts += 1;
                }
                newest(local.clone(), remote_entry.clone())
            }
            (true, false) => local.clone(),
            (false, true) => remote_entry.clone(),
            (false, false) => local.clone().or_else(|| remote_entry.clone()),
        };
        let Some(winner) = winner else { continue };
        if Some(&winner) != remote_entry.as_ref() {
            if winner.deleted {
                actions.push(Action::DeleteRemote(path.clone()));
            } else {
                actions.push(Action::Upload(path.clone()));
            }
        }
        if Some(&winner) != local.as_ref() {
            if winner.deleted {
                actions.push(Action::DeleteLocal(path.clone()));
            } else if local.as_ref().is_some_and(|entry| {
                !entry.deleted
                    && entry.content_hash == winner.content_hash
                    && entry.size == winner.size
            }) {
                // Metadata and chunk-layout changes do not need a replacement,
                // but recheck the bytes after network waits before saving state.
                actions.push(Action::VerifyLocal(path.clone()));
            } else {
                actions.push(Action::Download(path.clone(), winner.content_hash.clone()));
            }
        }
        merged.entries.insert(path, winner);
    }
    (merged, actions, conflicts)
}

fn preserve_unchanged_metadata(local: &mut Manifest, baseline: &Manifest) -> Result<()> {
    for (path, entry) in &mut local.entries {
        if let Some(previous) = baseline.entries.get(path) {
            if !previous.deleted && previous.content_hash == entry.content_hash {
                *entry = previous.clone();
            } else {
                let next = previous
                    .modified_ms
                    .checked_add(1)
                    .filter(|time| *time <= i64::MAX as u64)
                    .ok_or_else(|| {
                        Error::Centeral(format!("timestamp cannot advance for {path}"))
                    })?;
                entry.modified_ms = entry.modified_ms.max(next);
            }
        }
    }
    Ok(())
}

fn newest(left: Option<ManifestEntry>, right: Option<ManifestEntry>) -> Option<ManifestEntry> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let left_key = (
                left.modified_ms,
                &left.origin,
                &left.content_hash,
                left.deleted,
                left.size,
                left.chunks,
                &left.object_key,
            );
            let right_key = (
                right.modified_ms,
                &right.origin,
                &right.content_hash,
                right.deleted,
                right.size,
                right.chunks,
                &right.object_key,
            );
            Some(if left_key >= right_key { left } else { right })
        }
        (left, right) => left.or(right),
    }
}

async fn connect() -> Result<Client> {
    Client::connect(APP_ID)
        .await
        .map_err(|_| Error::CenteralUnavailable)
}

async fn register(client: &Client) -> Result<()> {
    client
        .register_app("CenteralSync", Vec::new())
        .await
        .map(|_| ())
        .map_err(centeral_error)
}

async fn reconcile_group_shares(
    client: &Client,
    set: &SyncSet,
    files_id: &str,
    manifest_id: &str,
    entries_id: &str,
) -> Result<()> {
    for group in client.groups().await.map_err(centeral_error)? {
        let selected = set.group_ids.contains(&group.id);
        let files_shared = group
            .resources
            .iter()
            .any(|resource| resource.app_id == APP_ID && resource.resource_id == files_id);
        let manifest_shared = group
            .resources
            .iter()
            .any(|resource| resource.app_id == APP_ID && resource.resource_id == manifest_id);
        if selected && !files_shared {
            client
                .share_resource(&group.id, files_id)
                .await
                .map_err(centeral_error)?;
        }
        if selected && !manifest_shared {
            client
                .share_resource(&group.id, manifest_id)
                .await
                .map_err(centeral_error)?;
        }
        if selected
            && !group
                .resources
                .iter()
                .any(|resource| resource.app_id == APP_ID && resource.resource_id == entries_id)
        {
            client
                .share_resource(&group.id, entries_id)
                .await
                .map_err(centeral_error)?;
        }
    }
    Ok(())
}

async fn read_remote_manifest(
    client: &Client,
    manifest_id: &str,
    entries_id: &str,
    temporary_dir: &Dir,
) -> Result<Manifest> {
    let mut manifest = read_legacy_manifest(client, manifest_id, temporary_dir).await?;
    let mut start = 0u64;
    loop {
        let blocks = client
            .log_read(entries_id, start, 1)
            .await
            .map_err(centeral_error)?;
        if blocks.is_empty() {
            break;
        }
        if blocks.len() != 1 || blocks[0].len() > MAX_ENTRY_RECORD_BYTES {
            return Err(Error::Centeral(
                "invalid manifest entry log response".into(),
            ));
        }
        apply_record(&mut manifest, &blocks[0])?;
        start = start
            .checked_add(1)
            .ok_or_else(|| Error::Centeral("manifest entry log is too large".into()))?;
    }
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Legacy whole-manifest values remain readable without mixing revisions or
/// holding a second full manifest in memory. The private snapshot is verified
/// before its JSON can influence reconciliation or deletion decisions.
async fn read_legacy_manifest(
    client: &Client,
    manifest_id: &str,
    temporary_dir: &Dir,
) -> Result<Manifest> {
    let mut snapshot = storage::Temporary::new(temporary_dir)?;
    let mut identity: Option<(String, u64)> = None;
    let mut offset = 0u64;
    loop {
        let page = client
            .kv_get_snapshot_range(
                manifest_id,
                MANIFEST_KEY,
                offset,
                CHUNK_SIZE as u32,
                identity.as_ref().map(|(hash, _)| hash.as_str()),
            )
            .await
            .map_err(centeral_error)?;
        let Some(next_identity) = validate_snapshot_page(
            &page,
            offset,
            identity.as_ref().map(|(hash, size)| (hash.as_str(), *size)),
        )?
        else {
            return Ok(Manifest::default());
        };
        let bytes = page.value.as_ref().expect("validated snapshot page exists");
        snapshot
            .file
            .as_mut()
            .expect("snapshot is open")
            .write_all(bytes)?;
        offset = offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::Centeral("legacy manifest is too large".into()))?;
        if offset == next_identity.1 {
            return decode_manifest_snapshot(snapshot, &next_identity.0, next_identity.1);
        }
        identity = Some(next_identity);
    }
}

fn validate_snapshot_page(
    page: &centeral_sdk::ValueRange,
    offset: u64,
    expected: Option<(&str, u64)>,
) -> Result<Option<(String, u64)>> {
    let invalid = || Error::Centeral("invalid or changed legacy manifest snapshot".into());
    let Some(bytes) = &page.value else {
        return if offset == 0
            && expected.is_none()
            && page.content_hash.is_none()
            && page.total_size == 0
        {
            Ok(None)
        } else {
            Err(invalid())
        };
    };
    let hash = page.content_hash.as_deref().ok_or_else(invalid)?;
    if !is_hex(hash, 64)
        || page.total_size > i64::MAX as u64
        || offset > page.total_size
        || (offset != 0 && expected.is_none())
        || expected.is_some_and(|(expected_hash, expected_size)| {
            hash != expected_hash || page.total_size != expected_size
        })
        || bytes.len() as u64 != (page.total_size - offset).min(CHUNK_SIZE as u64)
    {
        return Err(invalid());
    }
    Ok(Some((hash.into(), page.total_size)))
}

fn decode_manifest_snapshot(
    mut snapshot: storage::Temporary,
    expected_hash: &str,
    expected_size: u64,
) -> Result<Manifest> {
    let file = snapshot.file.as_mut().expect("snapshot is open");
    file.seek(SeekFrom::Start(0))?;
    let (hash, size) = digest_reader(file)?;
    if hash != expected_hash || size != expected_size {
        return Err(Error::Centeral(
            "legacy manifest snapshot failed content verification".into(),
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let manifest = serde_json::from_reader(file)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn apply_record(manifest: &mut Manifest, bytes: &[u8]) -> Result<()> {
    let record: EntryRecord = serde_json::from_slice(bytes)?;
    validate_manifest(&Manifest {
        entries: BTreeMap::from([(record.path.clone(), record.entry.clone())]),
    })?;
    let winner = newest(
        manifest.entries.get(&record.path).cloned(),
        Some(record.entry),
    )
    .expect("entry record always has a winner");
    manifest.entries.insert(record.path, winner);
    Ok(())
}

fn resource_metadata(set: &SyncSet) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("centeralsync.set_id".into(), set.id.clone()),
        ("centeralsync.name".into(), set.name.clone()),
        ("centeralsync.alpha".into(), "true".into()),
    ])
}

fn files_resource(id: &str) -> String {
    format!("sync/{id}/files")
}

fn manifest_resource(id: &str) -> String {
    format!("sync/{id}/manifest")
}

fn entries_resource(id: &str) -> String {
    format!("sync/{id}/entries")
}

fn scan_directory(root: &Dir, origin: &str) -> Result<Manifest> {
    let mut manifest = Manifest::default();
    scan_children(root, "", origin, &mut manifest)?;
    Ok(manifest)
}

fn scan_children(dir: &Dir, prefix: &str, origin: &str, manifest: &mut Manifest) -> Result<()> {
    use cap_fs_ext::DirExt;
    for item in dir.entries()? {
        let item = item?;
        let raw_name = item.file_name();
        let name = raw_name
            .to_str()
            .ok_or_else(|| Error::UnsafePath("non-UTF-8 filename".into()))?;
        if reserved_name(name) {
            continue;
        }
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        validate_path(&path)?;
        let kind = item.file_type()?;
        if kind.is_symlink() {
            return Err(Error::UnsafePath(path));
        }
        if kind.is_dir() {
            scan_children(&dir.open_dir_nofollow(name)?, &path, origin, manifest)?;
            continue;
        }
        if !kind.is_file() {
            return Err(Error::UnsafePath(path));
        }
        let mut file = storage::read_name(dir, name)?;
        let metadata = file.metadata()?;
        let (hash, size) = digest_reader(&mut file)?;
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok())
            .map(|duration| {
                duration
                    .as_millis()
                    .try_into()
                    .unwrap_or(i64::MAX as u64)
                    .min(i64::MAX as u64)
            })
            .unwrap_or_default();
        manifest.entries.insert(
            path,
            ManifestEntry {
                object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
                content_hash: hash,
                size,
                modified_ms,
                deleted: false,
                origin: origin.into(),
                chunks: chunk_count(size, CHUNK_SIZE as u64)?,
            },
        );
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    if is_hex(id, 32) {
        Ok(())
    } else {
        Err(Error::UnsafePath(format!("invalid sync space ID: {id}")))
    }
}

fn is_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_path(relative: &str) -> Result<()> {
    if relative.is_empty()
        || relative.len() > 4096
        || relative.split('/').any(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            part.is_empty()
                || matches!(part, "." | "..")
                || reserved_name(part)
                || part.ends_with(['.', ' '])
                || part.chars().any(|character| {
                    character.is_control()
                        || matches!(character, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
                })
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        })
    {
        return Err(Error::UnsafePath(relative.into()));
    }
    Ok(())
}

fn validate_config(config: &Config) -> Result<()> {
    let mut seen = BTreeSet::new();
    for set in &config.sets {
        validate_id(&set.id)?;
        if !seen.insert(&set.id) {
            return Err(Error::Centeral(
                "duplicate sync space ID in configuration".into(),
            ));
        }
    }
    Ok(())
}

fn chunk_count(size: u64, chunk_size: u64) -> Result<u32> {
    let count = size.div_ceil(chunk_size).max(1);
    if count > i32::MAX as u64 {
        return Err(Error::Centeral("file exceeds supported chunk count".into()));
    }
    count
        .try_into()
        .map_err(|_| Error::Centeral("file exceeds supported chunk count".into()))
}

fn entry_chunk_size(entry: &ManifestEntry) -> Result<u64> {
    match &entry.object_key {
        None => Ok(LEGACY_CHUNK_SIZE),
        Some(key) => {
            let (hash, size) = key
                .split_once('-')
                .ok_or_else(|| Error::Centeral("invalid object key".into()))?;
            if hash != entry.content_hash || !matches!(size, "32768" | "524288") {
                return Err(Error::Centeral("invalid object key".into()));
            }
            size.parse()
                .map_err(|_| Error::Centeral("invalid chunk size".into()))
        }
    }
}

fn validate_manifest(manifest: &Manifest) -> Result<()> {
    let mut folded = BTreeSet::new();
    for (path, entry) in &manifest.entries {
        validate_path(path)?;
        if !folded.insert(portable_identity(path)) {
            return Err(Error::UnsafePath(format!("case-colliding paths: {path}")));
        }
        if entry.origin.is_empty()
            || entry.origin.len() > 128
            || !entry
                .origin
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            || entry.modified_ms > i64::MAX as u64
            || entry.size > i64::MAX as u64
        {
            return Err(Error::Centeral(format!("invalid metadata for {path}")));
        }
        if entry.deleted {
            if !entry.content_hash.is_empty()
                || entry.size != 0
                || entry.chunks != 0
                || entry.object_key.is_some()
            {
                return Err(Error::Centeral(format!(
                    "invalid deletion metadata for {path}"
                )));
            }
        } else if !is_hex(&entry.content_hash, 64)
            || entry.chunks != chunk_count(entry.size, entry_chunk_size(entry)?)?
        {
            return Err(Error::Centeral(format!("invalid file metadata for {path}")));
        }
    }
    let live = manifest
        .entries
        .iter()
        .filter(|(_, entry)| !entry.deleted)
        .map(|(path, _)| portable_identity(path))
        .collect::<BTreeSet<_>>();
    for path in &live {
        let mut prefix = path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if live.contains(parent) {
                return Err(Error::UnsafePath(format!(
                    "file and directory collide: {path}"
                )));
            }
            prefix = parent;
        }
    }
    Ok(())
}

fn digest_reader(reader: &mut impl Read) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| Error::Centeral("file is too large".into()))?;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

fn portable_identity(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

fn reserved_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == ".centeralsync" || name.starts_with(".centeralsync-")
}

fn verify_current(root: &Dir, path: &str, expected: Option<&ManifestEntry>) -> Result<()> {
    let current = match storage::read(root, path) {
        Ok(mut file) => Some(digest_reader(&mut file)?),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let expected = expected
        .filter(|entry| !entry.deleted)
        .map(|entry| (entry.content_hash.clone(), entry.size));
    if current != expected {
        return Err(Error::Centeral(format!(
            "local file changed during synchronization: {path}; retry to reconcile"
        )));
    }
    Ok(())
}

fn verified_snapshot(
    root: &Dir,
    path: &str,
    expected: &ManifestEntry,
    temporary_dir: &Dir,
) -> Result<storage::Temporary> {
    let mut source = storage::read(root, path)?;
    let mut temporary = storage::Temporary::new(temporary_dir)?;
    let file = temporary.file.as_mut().expect("snapshot is open");
    std::io::copy(&mut source, file)?;
    file.seek(SeekFrom::Start(0))?;
    let (hash, size) = digest_reader(file)?;
    if hash != expected.content_hash || size != expected.size {
        return Err(Error::Centeral(format!(
            "local file changed during synchronization: {path}; retry to reconcile"
        )));
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(temporary)
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

async fn upload_file(
    client: &Client,
    resource_id: &str,
    path: &str,
    snapshot: &mut impl Read,
    entry: &ManifestEntry,
) -> Result<()> {
    let chunk_size = entry_chunk_size(entry)?;
    for index in 0..entry.chunks {
        let size = entry
            .size
            .saturating_sub(u64::from(index) * chunk_size)
            .min(chunk_size) as usize;
        let mut bytes = vec![0; size];
        snapshot.read_exact(&mut bytes)?;
        client
            .file_put(resource_id, &chunk_path(path, entry, index), bytes)
            .await
            .map_err(centeral_error)?;
    }
    Ok(())
}

async fn download_file(
    client: &Client,
    resource_id: &str,
    path: &str,
    entry: &ManifestEntry,
    root: &Dir,
    local: Option<&ManifestEntry>,
) -> Result<Option<String>> {
    let (parent, name) = storage::parent(root, path, true)?;
    let mut temporary = storage::Temporary::new(&parent)?;
    let mut hasher = Sha256::new();
    let chunk_size = entry_chunk_size(entry)?;
    for index in 0..entry.chunks {
        let chunk = client
            .file_get(resource_id, &chunk_path(path, entry, index))
            .await
            .map_err(centeral_error)?
            .ok_or_else(|| Error::Centeral(format!("remote file chunk disappeared: {path}")))?;
        let expected_size = entry
            .size
            .saturating_sub(u64::from(index) * chunk_size)
            .min(chunk_size);
        if chunk.len() as u64 != expected_size {
            return Err(Error::Centeral(format!(
                "remote chunk has incorrect size: {path}"
            )));
        }
        hasher.update(&chunk);
        temporary
            .file
            .as_mut()
            .expect("download is open")
            .write_all(&chunk)?;
    }
    if hex::encode(hasher.finalize()) != entry.content_hash {
        return Err(Error::Centeral(format!(
            "content verification failed for {path}"
        )));
    }
    temporary.check_publication_support()?;
    let claim = prepare_target(root, path, local)?;
    if let Err(error) = temporary.publish(&name) {
        if let Some(claim) = &claim {
            let restored = claim.restore(&parent);
            return Err(Error::Preserved {
                message: format!(
                    "cannot publish {path}: {error} (restore: {:?})",
                    restored.err()
                ),
                location: claim.location.clone(),
            });
        }
        return Err(error);
    }
    Ok(claim.map(|claim| claim.location))
}

fn preserve_current(
    root: &Dir,
    path: &str,
    expected: Option<&ManifestEntry>,
) -> Result<Option<storage::Claim>> {
    verify_current(root, path, expected)?;
    let Some(expected) = expected.filter(|entry| !entry.deleted) else {
        return Ok(None);
    };
    let (parent, name) = storage::parent(root, path, false)?;
    let prefix = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let claim = storage::claim(&parent, &name, prefix)?;
    let verified =
        storage::read_name(&claim.dir, &name).and_then(|mut file| digest_reader(&mut file));
    if verified
        .as_ref()
        .is_ok_and(|(hash, size)| hash == &expected.content_hash && *size == expected.size)
    {
        return Ok(Some(claim));
    }
    let restored = claim.restore(&parent);
    Err(Error::Preserved {
        message: format!(
            "local file changed while claiming {path} (restore: {:?})",
            restored.err()
        ),
        location: claim.location,
    })
}

fn prepare_target(
    root: &Dir,
    path: &str,
    expected: Option<&ManifestEntry>,
) -> Result<Option<storage::Claim>> {
    use cap_fs_ext::DirExt;
    if expected.is_none_or(|entry| entry.deleted) {
        let (parent, name) = storage::parent(root, path, false)?;
        match parent.symlink_metadata(&name) {
            Ok(metadata) if metadata.is_dir() => {
                let dir = parent.open_dir_nofollow(&name)?;
                require_recovery_only(&dir, path)?;
                let prefix = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                let claim = storage::claim_directory(&parent, &name, prefix)?;
                let claimed =
                    claim
                        .dir
                        .open_dir_nofollow(&name)
                        .map_err(|error| Error::Preserved {
                            message: format!("cannot inspect claimed directory: {error}"),
                            location: claim.location.clone(),
                        })?;
                if let Err(error) = require_recovery_only(&claimed, path) {
                    return Err(Error::Preserved {
                        message: format!("directory changed during synchronization: {error}"),
                        location: claim.location,
                    });
                }
                return Ok(Some(claim));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    preserve_current(root, path, expected)
}

fn require_recovery_only(dir: &Dir, path: &str) -> Result<()> {
    for child in dir.entries()? {
        let child = child?;
        let name = child.file_name();
        if !name.to_str().is_some_and(reserved_name) {
            return Err(Error::Centeral(format!(
                "directory contains local content that must be preserved: {path}"
            )));
        }
    }
    Ok(())
}

fn chunk_path(path: &str, entry: &ManifestEntry, index: u32) -> String {
    format!(
        ".centeralsync/objects/{}/{index:08}",
        entry
            .object_key
            .clone()
            .unwrap_or_else(|| digest(path.as_bytes()))
    )
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| {
            duration
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX as u64)
                .min(i64::MAX as u64)
        })
        .unwrap_or_default()
}

fn fallback_name(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        format!("Sync {}", &hex::encode(rand::random::<[u8; 4]>())[..6])
    } else {
        value.into()
    }
}

fn centeral_error(error: centeral_sdk::Error) -> Error {
    Error::Centeral(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(hash: &str, modified_ms: u64, origin: &str) -> ManifestEntry {
        ManifestEntry {
            content_hash: hash.into(),
            size: 1,
            modified_ms,
            deleted: false,
            origin: origin.into(),
            chunks: 1,
            object_key: None,
        }
    }

    #[test]
    fn newer_remote_conflict_downloads() {
        let base = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("base", 1, "a"))]),
        };
        let local = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("local", 2, "a"))]),
        };
        let remote = Manifest {
            entries: BTreeMap::from([("note.txt".into(), entry("remote", 3, "b"))]),
        };
        let (merged, actions, conflicts) = merge_manifests(&base, &local, &remote, "a", 4);
        assert_eq!(conflicts, 1);
        assert_eq!(merged.entries["note.txt"].content_hash, "remote");
        assert_eq!(
            actions,
            vec![Action::Download("note.txt".into(), "remote".into())]
        );
    }

    #[test]
    fn metadata_only_change_verifies_without_replacing_identical_bytes() {
        let bytes = vec![7u8; CHUNK_SIZE + 1];
        let mut old = valid_entry(&bytes, 1, "a");
        old.object_key = None;
        old.chunks = 1;
        let state = Manifest {
            entries: BTreeMap::from([("note.txt".into(), old)]),
        };
        let new = valid_entry(&bytes, 2, "b");
        let remote = Manifest {
            entries: BTreeMap::from([("note.txt".into(), new.clone())]),
        };
        let (merged, actions, _) = merge_manifests(&state, &state, &remote, "a", 3);
        assert_eq!(merged, remote);
        assert_eq!(actions, vec![Action::VerifyLocal("note.txt".into())]);
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("note.txt"), &bytes).unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        assert!(verify_current(&root, "note.txt", Some(&new)).is_ok());
        std::fs::write(
            folder.path().join("note.txt"),
            b"edited during network wait",
        )
        .unwrap();
        assert!(verify_current(&root, "note.txt", Some(&new)).is_err());
    }

    #[test]
    fn local_deletion_produces_remote_tombstone() {
        let base = Manifest {
            entries: BTreeMap::from([("old.txt".into(), entry("old", 1, "a"))]),
        };
        let (merged, actions, _) = merge_manifests(&base, &Manifest::default(), &base, "a", 9);
        assert!(merged.entries["old.txt"].deleted);
        assert_eq!(actions, vec![Action::DeleteRemote("old.txt".into())]);
    }

    #[test]
    fn deletion_tombstones_survive_later_reconciliation() {
        let tombstone = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 9,
            deleted: true,
            origin: "a".into(),
            chunks: 0,
            object_key: None,
        };
        let state = Manifest {
            entries: BTreeMap::from([("old.txt".into(), tombstone.clone())]),
        };
        let (merged, actions, _) = merge_manifests(&state, &Manifest::default(), &state, "a", 10);
        assert_eq!(merged.entries["old.txt"], tombstone);
        assert!(actions.is_empty());
    }

    #[test]
    fn rejects_parent_traversal_from_remote() {
        for path in [
            "../secret",
            "/absolute",
            "a//b",
            "a/./b",
            "a/../b",
            "C:\\secret",
            "a\\b",
            ".centeralsync/objects",
            "a/.centeralsync-backup-x",
            "CON.txt",
            "a.",
            "a ",
        ] {
            assert!(validate_path(path).is_err(), "accepted {path}");
        }
        assert!(validate_path("notes/meeting.txt").is_ok());
    }

    #[test]
    fn empty_names_receive_a_readable_fallback() {
        assert!(fallback_name("  ").starts_with("Sync "));
    }

    fn valid_entry(bytes: &[u8], modified_ms: u64, origin: &str) -> ManifestEntry {
        let hash = digest(bytes);
        ManifestEntry {
            object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
            content_hash: hash,
            size: bytes.len() as u64,
            modified_ms,
            deleted: false,
            origin: origin.into(),
            chunks: chunk_count(bytes.len() as u64, CHUNK_SIZE as u64).unwrap(),
        }
    }

    #[test]
    fn snapshot_pages_reject_changed_or_missing_identity_and_wrong_bounds() {
        let hash = digest(b"manifest");
        let first = centeral_sdk::ValueRange {
            value: Some(vec![b' '; CHUNK_SIZE]),
            content_hash: Some(hash.clone()),
            total_size: CHUNK_SIZE as u64 + 2,
        };
        assert_eq!(
            validate_snapshot_page(&first, 0, None).unwrap(),
            Some((hash.clone(), first.total_size))
        );
        let mut second = centeral_sdk::ValueRange {
            value: Some(vec![b'{', b'}']),
            content_hash: Some(hash.clone()),
            total_size: first.total_size,
        };
        let expected = Some((hash.as_str(), first.total_size));
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_ok());
        second.content_hash = Some(digest(b"another revision"));
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.content_hash = Some(hash.clone());
        second.total_size += 1;
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.total_size -= 1;
        second.value = Some(vec![b'{']);
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        second.value = None;
        second.content_hash = None;
        second.total_size = 0;
        assert!(validate_snapshot_page(&second, CHUNK_SIZE as u64, expected).is_err());
        assert_eq!(validate_snapshot_page(&second, 0, None).unwrap(), None);
    }

    #[test]
    fn snapshot_content_is_verified_before_json_is_applied() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let bytes = br#"{"entries":{}}"#;
        for (expected_hash, expected_size) in [
            (digest(b"different bytes"), bytes.len() as u64),
            (digest(bytes), bytes.len() as u64 + 1),
            (digest(bytes), bytes.len() as u64),
        ] {
            let mut snapshot = storage::Temporary::new(&root).unwrap();
            snapshot.file.as_mut().unwrap().write_all(bytes).unwrap();
            let result = decode_manifest_snapshot(snapshot, &expected_hash, expected_size);
            assert_eq!(
                result.is_ok(),
                expected_hash == digest(bytes) && expected_size == bytes.len() as u64
            );
        }
    }

    #[test]
    fn rejects_invalid_ids_before_touching_folder_or_state() {
        let config = tempfile::tempdir().unwrap();
        let mut engine = SyncEngine::open(config.path().to_owned()).unwrap();
        let folder = config.path().join("must-not-be-created");
        for id in [
            "../config",
            "",
            "DEADBEEF",
            "g0000000000000000000000000000000",
        ] {
            assert!(
                engine
                    .attach_set(id, "test", folder.clone(), vec![])
                    .is_err()
            );
            assert!(engine.remove_set(id).is_err());
        }
        assert!(!folder.exists());
        assert!(config.path().join("config.json").is_file());
    }

    #[test]
    fn stale_engine_configuration_preserves_other_writer_and_lock_rejects_overlap() {
        let config = tempfile::tempdir().unwrap();
        let first_folder = tempfile::tempdir().unwrap();
        let second_folder = tempfile::tempdir().unwrap();
        let mut first = SyncEngine::open(config.path().to_owned()).unwrap();
        let mut second = SyncEngine::open(config.path().to_owned()).unwrap();
        first
            .add_set("first", first_folder.path().to_owned(), vec![])
            .unwrap();
        second
            .add_set("second", second_folder.path().to_owned(), vec![])
            .unwrap();
        assert_eq!(second.sets().len(), 2);
        let lock = storage::lock(&first.config_root).unwrap();
        assert!(
            second
                .set_enabled(&second.sets()[0].id.clone(), false)
                .is_err()
        );
        drop(lock);
        assert_eq!(
            SyncEngine::open(config.path().to_owned())
                .unwrap()
                .sets()
                .len(),
            2
        );
    }

    #[test]
    fn atomic_replacement_preserves_previous_bytes_when_target_is_unsafe() {
        let root = tempfile::tempdir().unwrap();
        let dir = storage::directory(root.path(), false).unwrap();
        std::fs::write(root.path().join("note.txt"), b"old").unwrap();
        storage::atomic_write(&dir, "note.txt", b"new").unwrap();
        assert_eq!(std::fs::read(root.path().join("note.txt")).unwrap(), b"new");
        std::fs::create_dir(root.path().join("folder")).unwrap();
        std::fs::write(root.path().join("folder/keep.txt"), b"keep").unwrap();
        assert!(storage::atomic_write(&dir, "folder", b"replacement").is_err());
        assert_eq!(
            std::fs::read(root.path().join("folder/keep.txt")).unwrap(),
            b"keep"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_roots_ancestors_and_files_without_touching_external_bytes() {
        use std::os::unix::fs::symlink;
        let folder = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(external.path().join("keep.txt"), b"keep").unwrap();
        symlink(external.path(), folder.path().join("escape")).unwrap();
        symlink(
            external.path().join("keep.txt"),
            folder.path().join("link.txt"),
        )
        .unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        assert!(storage::directory(&folder.path().join("escape"), false).is_err());
        assert!(storage::parent(&root, "escape/keep.txt", true).is_err());
        assert!(storage::read(&root, "link.txt").is_err());
        assert!(storage::remove(&root, "link.txt").is_err());
        assert!(storage::atomic_write(&root, "link.txt", b"bad").is_err());
        assert!(scan_directory(&root, "a").is_err());
        assert_eq!(
            std::fs::read(external.path().join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn malformed_manifests_and_case_or_directory_aliases_fail_closed() {
        let good = valid_entry(b"hello", 1, "a");
        let mut manifest = Manifest {
            entries: BTreeMap::from([("hello.txt".into(), good.clone())]),
        };
        assert!(validate_manifest(&manifest).is_ok());
        manifest.entries.get_mut("hello.txt").unwrap().chunks = u32::MAX;
        assert!(validate_manifest(&manifest).is_err());
        let unicode = Manifest {
            entries: BTreeMap::from([
                ("é.txt".into(), valid_entry(b"a", 1, "a")),
                ("e\u{301}.txt".into(), valid_entry(b"b", 1, "b")),
            ]),
        };
        assert!(validate_manifest(&unicode).is_err());
        manifest.entries.insert("hello.txt".into(), good.clone());
        manifest.entries.insert("HELLO.txt".into(), good.clone());
        assert!(validate_manifest(&manifest).is_err());
        manifest.entries.remove("HELLO.txt");
        manifest.entries.insert("hello.txt/child".into(), good);
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn immutable_objects_keep_legacy_addressing_and_distinguish_chunk_layouts() {
        let mut entry = valid_entry(b"bytes", 1, "a");
        let small = chunk_path("note.txt", &entry, 0);
        entry.object_key = Some(format!("{}-524288", entry.content_hash));
        let big = chunk_path("note.txt", &entry, 0);
        entry.object_key = None;
        let legacy = chunk_path("note.txt", &entry, 0);
        assert_ne!(small, big);
        assert_ne!(small, legacy);
        assert_eq!(
            legacy,
            format!(".centeralsync/objects/{}/00000000", digest(b"note.txt"))
        );
    }

    #[test]
    fn local_edits_and_deletion_cannot_be_overwritten_after_scan() {
        let folder = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("note.txt"), b"before").unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let config_root = storage::directory(config.path(), false).unwrap();
        let scanned = scan_directory(&root, "a").unwrap();
        std::fs::write(folder.path().join("note.txt"), b"after").unwrap();
        assert!(
            verified_snapshot(
                &root,
                "note.txt",
                &scanned.entries["note.txt"],
                &config_root
            )
            .is_err()
        );
        assert!(verify_current(&root, "note.txt", Some(&scanned.entries["note.txt"])).is_err());
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"after"
        );
    }

    #[test]
    fn entry_log_is_order_independent_and_tombstones_survive_replay() {
        let older = EntryRecord {
            path: "note.txt".into(),
            entry: valid_entry(b"older", 1, "a"),
        };
        let newer = EntryRecord {
            path: "note.txt".into(),
            entry: valid_entry(b"newer", 2, "b"),
        };
        let mut tombstone = newer.entry.clone();
        tombstone.deleted = true;
        tombstone.modified_ms = 3;
        tombstone.content_hash.clear();
        tombstone.size = 0;
        tombstone.chunks = 0;
        tombstone.object_key = None;
        let deletion = EntryRecord {
            path: "note.txt".into(),
            entry: tombstone.clone(),
        };
        for records in [[&older, &newer, &deletion], [&deletion, &newer, &older]] {
            let mut manifest = Manifest::default();
            for record in records {
                apply_record(&mut manifest, &serde_json::to_vec(record).unwrap()).unwrap();
            }
            assert_eq!(manifest.entries["note.txt"], tombstone);
        }
        assert!(apply_record(&mut Manifest::default(), b"{\"path\":\"../bad\"}").is_err());
    }

    #[test]
    fn recreated_target_survives_publication_and_restore_attempts() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        std::fs::write(folder.path().join("note.txt"), b"previous").unwrap();
        let expected = valid_entry(b"previous", 1, "a");
        let claim = preserve_current(&root, "note.txt", Some(&expected))
            .unwrap()
            .unwrap();
        std::fs::write(folder.path().join("note.txt"), b"recreated by editor").unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote")
            .unwrap();
        assert!(download.publish("note.txt").is_err());
        assert!(claim.restore(&root).is_err());
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"recreated by editor"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location)).unwrap(),
            b"previous"
        );
    }

    #[test]
    fn open_editor_can_finish_writing_preserved_inode_after_replacement() {
        let folder = tempfile::tempdir().unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        std::fs::write(folder.path().join("note.txt"), b"before").unwrap();
        let mut editor = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.path().join("note.txt"))
            .unwrap();
        let expected = valid_entry(b"before", 1, "a");
        let claim = preserve_current(&root, "note.txt", Some(&expected))
            .unwrap()
            .unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote")
            .unwrap();
        download.publish("note.txt").unwrap();
        editor.write_all(b"editor").unwrap();
        editor.sync_all().unwrap();
        drop(editor);
        assert_eq!(
            std::fs::read(folder.path().join("note.txt")).unwrap(),
            b"remote"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location)).unwrap(),
            b"editor"
        );
        assert_eq!(scan_directory(&root, "a").unwrap().entries.len(), 1);
    }

    #[test]
    fn directory_to_file_keeps_recovery_bytes_and_late_editor_children() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("a")).unwrap();
        std::fs::create_dir(folder.path().join("a/.centeralsync-preserved-existing")).unwrap();
        std::fs::write(
            folder
                .path()
                .join("a/.centeralsync-preserved-existing/prior.txt"),
            b"prior",
        )
        .unwrap();
        let root = storage::directory(folder.path(), false).unwrap();
        let editor_directory = storage::directory(&folder.path().join("a"), false).unwrap();
        let claim = prepare_target(&root, "a", None).unwrap().unwrap();
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        editor_directory
            .open_with("late.txt", &options)
            .unwrap()
            .write_all(b"late edit")
            .unwrap();
        let mut download = storage::Temporary::new(&root).unwrap();
        download
            .file
            .as_mut()
            .unwrap()
            .write_all(b"remote file")
            .unwrap();
        download.publish("a").unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("a")).unwrap(),
            b"remote file"
        );
        assert_eq!(
            std::fs::read(folder.path().join(&claim.location).join("late.txt")).unwrap(),
            b"late edit"
        );
        assert_eq!(
            std::fs::read(
                folder
                    .path()
                    .join(&claim.location)
                    .join(".centeralsync-preserved-existing/prior.txt")
            )
            .unwrap(),
            b"prior"
        );
        std::fs::create_dir(folder.path().join("nonempty")).unwrap();
        std::fs::write(folder.path().join("nonempty/keep.txt"), b"keep").unwrap();
        assert!(prepare_target(&root, "nonempty", None).is_err());
        assert_eq!(
            std::fs::read(folder.path().join("nonempty/keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn failed_claim_recovery_location_survives_configuration_reload() {
        let config = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut engine = SyncEngine::open(config.path().to_owned()).unwrap();
        engine
            .add_set("recovery", folder.path().to_owned(), vec![])
            .unwrap();
        let location = ".centeralsync-preserved-example/note.txt".to_owned();
        let error = engine.record_preservation_error(
            0,
            Error::Preserved {
                message: "target recreated".into(),
                location: location.clone(),
            },
        );
        assert!(error.to_string().contains(&location));
        let reopened = SyncEngine::open(config.path().to_owned()).unwrap();
        assert_eq!(reopened.sets()[0].preserved_copies, vec![location]);
    }

    #[tokio::test]
    async fn two_clients_upload_attach_modify_and_delete_through_centeral() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());

        let first_config = tempfile::tempdir().unwrap();
        let first_folder = tempfile::tempdir().unwrap();
        std::fs::write(first_folder.path().join("note.txt"), b"first").unwrap();
        let large = (0..(CHUNK_SIZE * 2 + 17))
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(first_folder.path().join("large.bin"), &large).unwrap();
        let mut first =
            SyncEngine::open_with_endpoint(first_config.path().to_path_buf(), endpoint.clone())
                .unwrap();
        let set = first
            .add_set("Notes", first_folder.path().to_path_buf(), Vec::new())
            .unwrap();
        // Seed the exact old format, including chunks too large for Android
        // Binder's JSON transport. New engines must still read it unchanged.
        let legacy = vec![173u8; LEGACY_CHUNK_SIZE as usize * 2 + 17];
        let mut legacy_entry = valid_entry(&legacy, 1, "a");
        legacy_entry.object_key = None;
        legacy_entry.chunks = chunk_count(legacy.len() as u64, LEGACY_CHUNK_SIZE).unwrap();
        let legacy_client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        register(&legacy_client).await.unwrap();
        legacy_client
            .register_resource(
                &files_resource(&set.id),
                "legacy files",
                ResourceKind::Hyperdrive,
                resource_metadata(&set),
            )
            .await
            .unwrap();
        legacy_client
            .register_resource(
                &manifest_resource(&set.id),
                "legacy manifest",
                ResourceKind::KeyValue,
                resource_metadata(&set),
            )
            .await
            .unwrap();
        for (index, chunk) in legacy.chunks(LEGACY_CHUNK_SIZE as usize).enumerate() {
            legacy_client
                .file_put(
                    &files_resource(&set.id),
                    &chunk_path("legacy.bin", &legacy_entry, index as u32),
                    chunk.to_vec(),
                )
                .await
                .unwrap();
        }
        let legacy_manifest = Manifest {
            entries: BTreeMap::from([("legacy.bin".into(), legacy_entry.clone())]),
        };
        legacy_client
            .kv_put(&manifest_resource(&set.id), MANIFEST_KEY, {
                // Legal JSON whitespace forces multi-page acquisition while
                // retaining the original legacy manifest and file count.
                let mut bytes = vec![b' '; CHUNK_SIZE + 1];
                bytes.extend(serde_json::to_vec(&legacy_manifest).unwrap());
                bytes
            })
            .await
            .unwrap();
        let uploaded = first.sync(&set.id).await.unwrap();
        assert_eq!(uploaded.uploaded, 2);
        assert_eq!(uploaded.downloaded, 1);
        assert_eq!(
            std::fs::read(first_folder.path().join("legacy.bin")).unwrap(),
            legacy
        );

        let second_config = tempfile::tempdir().unwrap();
        let second_folder = tempfile::tempdir().unwrap();
        let mut second =
            SyncEngine::open_with_endpoint(second_config.path().to_path_buf(), endpoint.clone())
                .unwrap();
        assert_eq!(second.available_sets().await.unwrap()[0].id, set.id);
        second
            .attach_set(
                set.id.clone(),
                "Notes",
                second_folder.path().to_path_buf(),
                Vec::new(),
            )
            .unwrap();
        let downloaded = second.sync(&set.id).await.unwrap();
        assert_eq!(downloaded.downloaded, 3);
        assert_eq!(
            std::fs::read(second_folder.path().join("legacy.bin")).unwrap(),
            legacy
        );
        assert_eq!(
            std::fs::read(second_folder.path().join("note.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(second_folder.path().join("large.bin")).unwrap(),
            large
        );

        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(second_folder.path().join("note.txt"), b"second").unwrap();
        second.sync(&set.id).await.unwrap();
        first.sync(&set.id).await.unwrap();
        assert_eq!(
            std::fs::read(first_folder.path().join("note.txt")).unwrap(),
            b"second"
        );

        std::fs::remove_file(first_folder.path().join("note.txt")).unwrap();
        first.sync(&set.id).await.unwrap();
        second.sync(&set.id).await.unwrap();
        assert!(!second_folder.path().join("note.txt").exists());
        assert!(
            legacy_client
                .file_get(
                    &files_resource(&set.id),
                    &chunk_path("legacy.bin", &legacy_entry, 0)
                )
                .await
                .unwrap()
                .is_some()
        );
        // Unchanged passes append no new metadata records.
        let before = legacy_client
            .log_read(&entries_resource(&set.id), 0, 100)
            .await
            .unwrap()
            .len();
        second.sync(&set.id).await.unwrap();
        assert_eq!(
            legacy_client
                .log_read(&entries_resource(&set.id), 0, 100)
                .await
                .unwrap()
                .len(),
            before
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn stale_publishers_keep_distinct_paths_when_one_goes_offline() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let writer_a = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        let writer_b = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        register(&writer_a).await.unwrap();
        register(&writer_b).await.unwrap();
        let config = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut engine =
            SyncEngine::open_with_endpoint(config.path().to_owned(), endpoint.clone()).unwrap();
        let set = engine
            .add_set("concurrent", folder.path().to_owned(), vec![])
            .unwrap();
        engine.sync(&set.id).await.unwrap();
        // Both writers publish from the same empty baseline. The payload writes
        // finish first; neither writer depends on the other being online later.
        let a = valid_entry(b"from a", 10, "a");
        let b = valid_entry(b"from b", 10, "b");
        writer_a
            .file_put(
                &files_resource(&set.id),
                &chunk_path("a.txt", &a, 0),
                b"from a".to_vec(),
            )
            .await
            .unwrap();
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("b.txt", &b, 0),
                b"from b".to_vec(),
            )
            .await
            .unwrap();
        let a_record = serde_json::to_vec(&EntryRecord {
            path: "a.txt".into(),
            entry: a.clone(),
        })
        .unwrap();
        let b_record = serde_json::to_vec(&EntryRecord {
            path: "b.txt".into(),
            entry: b.clone(),
        })
        .unwrap();
        let entries_id = entries_resource(&set.id);
        let (left, right) = tokio::join!(
            writer_a.log_append(&entries_id, a_record),
            writer_b.log_append(&entries_id, b_record)
        );
        left.unwrap();
        right.unwrap();
        drop(writer_a);
        engine.sync(&set.id).await.unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("a.txt")).unwrap(),
            b"from a"
        );
        assert_eq!(
            std::fs::read(folder.path().join("b.txt")).unwrap(),
            b"from b"
        );
        // Same-path records converge independently of append arrival order.
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("shared.txt", &a, 0),
                b"from a".to_vec(),
            )
            .await
            .unwrap();
        writer_b
            .file_put(
                &files_resource(&set.id),
                &chunk_path("shared.txt", &b, 0),
                b"from b".to_vec(),
            )
            .await
            .unwrap();
        for entry in [&b, &a] {
            writer_b
                .log_append(
                    &entries_id,
                    serde_json::to_vec(&EntryRecord {
                        path: "shared.txt".into(),
                        entry: entry.clone(),
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
        }
        engine.sync(&set.id).await.unwrap();
        assert_eq!(
            std::fs::read(folder.path().join("shared.txt")).unwrap(),
            b"from b"
        );
        server_task.abort();
    }
}
