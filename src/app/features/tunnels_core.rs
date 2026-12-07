//! Main-app tunnel publications and recoverable persistent local TCP/UDP listeners.
use super::Context;
use centeral_sdk::{
    Client,
    protocol::{GroupRecord, GroupRole, ResourceKind, ResourceRecord, Target, TunnelTransport},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

#[path = "tunnels_core_operations.rs"]
mod operations;
use operations::ForwardJournal;

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeral.tunnels";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeral.tunnels.qa";
const DESCRIPTOR_KEY: &str = "descriptor";
const DESCRIPTOR_LIMIT: u32 = 8192;
const MAX_OWNED: usize = 64;
const MAX_FORWARDS: usize = 32;
const MAX_LEDGER_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub groups: Vec<GroupRecord>,
    pub owned: Vec<OwnedTunnel>,
    pub remote: Vec<RemoteTunnel>,
    pub forwards: Vec<Forward>,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnedTunnel {
    pub service_id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub transport: TunnelTransport,
    pub group_id: Option<String>,
    pub active: bool,
    pub cleanup_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Publish {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub transport: TunnelTransport,
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTunnel {
    pub account_id: String,
    pub device_id: String,
    pub service_id: String,
    pub tunnel_id: String,
    pub display_name: String,
    pub transport: TunnelTransport,
}

#[derive(Clone, Debug)]
pub struct Forward {
    pub transport: TunnelTransport,
    pub id: String,
    pub host: String,
    pub port: u16,
    pub display_name: String,
    pub status: String,
    pub recorded_error: Option<String>,
    pub address_available: bool,
    pub can_retry: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Descriptor {
    schema: u8,
    #[serde(flatten)]
    remote: RemoteTunnel,
    active: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Publication {
    owned: OwnedTunnel,
    descriptor: Descriptor,
}

#[derive(Debug, Serialize, Deserialize)]
struct Ledger {
    schema: u8,
    account_id: String,
    device_id: String,
    publications: Vec<Publication>,
    #[serde(default)]
    forward_operations: ForwardJournal,
}

struct Store {
    root: PathBuf,
    _lock: Arc<File>,
    pending_write: Option<tokio::task::JoinHandle<Result<(), String>>>,
    loaded: Option<Ledger>,
}

struct Inner {
    client: Client,
    account_id: String,
    device_id: String,
    store: Store,
    publications: BTreeMap<String, Publication>,
    forward_operations: ForwardJournal,
    closing: bool,
    notices: Vec<String>,
}

#[derive(Clone)]
pub struct Engine(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TunnelEngine { provider: <pinned> }")
    }
}

impl Engine {
    /// Supplies a bound state for CPU-only reducer tests without making any SDK request.
    #[cfg(test)]
    pub(super) fn fixture_without_provider(context: &Context) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            client: Client::from_pinned_endpoint(APP_ID, context.endpoint.clone())
                .expect("synthetic fixture endpoint must be structurally valid"),
            account_id: context.account_id.clone(),
            device_id: "fixture-device".into(),
            store: Store {
                root: PathBuf::new(),
                _lock: Arc::new(tempfile::tempfile().expect("anonymous fixture file")),
                pending_write: None,
                loaded: None,
            },
            publications: BTreeMap::new(),
            forward_operations: ForwardJournal::default(),
            closing: false,
            notices: Vec::new(),
        })))
    }

    pub async fn connect(context: Context) -> Result<Self, String> {
        let root = context.config_dir.join("tunnels");
        let mut store = tokio::task::spawn_blocking(move || Store::open(root))
            .await
            .map_err(|_| "Tunnel storage worker stopped".to_owned())??;
        let client = Client::connect_to_endpoint(APP_ID, context.endpoint)
            .await
            .map_err(describe)?;
        let (account_id, _) = client.identity().await.map_err(describe)?;
        if account_id != context.account_id {
            return Err("The account changed; reopen Tunnels for the current account".into());
        }
        let current = client
            .devices()
            .await
            .map_err(describe)?
            .into_iter()
            .filter(|device| device.current && !device.revoked)
            .collect::<Vec<_>>();
        if current.len() != 1 || !valid_device_segment(&current[0].id) {
            return Err("Centeral could not identify the current device".into());
        }
        let device_id = current[0].id.clone();
        let (publications, mut forward_operations) = match store.loaded.take() {
            Some(ledger) => {
                validate_ledger(&ledger, &account_id, &device_id)?;
                (
                    ledger
                        .publications
                        .into_iter()
                        .map(|p| (p.owned.service_id.clone(), p))
                        .collect(),
                    ledger.forward_operations,
                )
            }
            None => (BTreeMap::new(), ForwardJournal::default()),
        };
        forward_operations.mark_recovered();
        client
            .register_app(
                "Centeral Tunnels",
                vec!["centeral.tunnels".into(), "centeral.tunnel.udp".into()],
            )
            .await
            .map_err(describe)?;
        let mut inner = Inner {
            client,
            account_id,
            device_id,
            store,
            publications,
            forward_operations,
            closing: false,
            notices: Vec::new(),
        };
        let ids = inner.publications.keys().cloned().collect::<Vec<_>>();
        let mut failures = Vec::new();
        for id in ids {
            if let Err(error) = inner.retire(&id).await {
                failures.push(error);
                break;
            }
        }
        if !failures.is_empty() {
            return Err(format!(
                "Previous tunnel cleanup is unfinished. Retry after Centeral is ready. {}",
                failures.join("; ")
            ));
        }
        Ok(Self(Arc::new(Mutex::new(inner))))
    }

    pub async fn snapshot(&self) -> Result<Snapshot, String> {
        let mut inner = self.0.lock().await;
        inner.check_account().await?;
        inner.snapshot().await
    }

    pub async fn publish(&self, input: Publish) -> Result<Snapshot, String> {
        validate_publish(&input)?;
        let mut inner = self.0.lock().await;
        inner.admit().await?;
        if inner.publications.len() >= MAX_OWNED {
            return Err("Close an existing service before publishing another".into());
        }
        if inner.publications.values().any(|publication| {
            !publication.owned.active || publication.owned.cleanup_error.is_some()
        }) {
            return Err("Finish the pending service cleanup before publishing another".into());
        }
        if let Some(group_id) = &input.group_id {
            let permitted = inner
                .client
                .groups()
                .await
                .map_err(describe)?
                .iter()
                .any(|group| {
                    group.id == *group_id
                        && group.members.iter().any(|member| {
                            member.public_key == inner.account_id && member.role == GroupRole::Admin
                        })
                });
            if !permitted {
                return Err(
                    "The selected group is unavailable or you can no longer manage its sharing"
                        .into(),
                );
            }
        }
        let service_id = hex::encode(rand::random::<[u8; 16]>());
        let tunnel_id = hex::encode(rand::random::<[u8; 16]>());
        let publication = Publication {
            owned: OwnedTunnel {
                service_id: service_id.clone(),
                name: input.name.trim().into(),
                host: input.host.trim().into(),
                port: input.port,
                transport: input.transport,
                group_id: input.group_id,
                active: false,
                cleanup_error: None,
            },
            descriptor: Descriptor {
                schema: 1,
                remote: RemoteTunnel {
                    account_id: inner.account_id.clone(),
                    device_id: inner.device_id.clone(),
                    service_id: service_id.clone(),
                    tunnel_id,
                    display_name: input.name.trim().into(),
                    transport: input.transport,
                },
                active: true,
            },
        };
        // Persist ownership before an IPC call can create a publication but lose its response.
        inner
            .publications
            .insert(service_id.clone(), publication.clone());
        if let Err(error) = inner.save().await {
            inner.publications.remove(&service_id);
            return Err(error);
        }
        let publish_result = inner.publish_one(&publication).await;
        if let Err(error) = publish_result {
            return match inner.retire(&service_id).await {
                Ok(()) => Err(format!("Service was not published: {error}")),
                Err(cleanup) => Err(format!(
                    "Service was not published: {error}. Cleanup needs retry: {cleanup}"
                )),
            };
        }
        if let Some(current) = inner.publications.get_mut(&service_id) {
            current.owned.active = true;
        }
        if let Err(error) = inner.save().await {
            return match inner.retire(&service_id).await {
                Ok(()) => Err(format!(
                    "Could not save service state: {error}; the publication was closed"
                )),
                Err(cleanup) => Err(format!(
                    "Could not save service state: {error}. Cleanup needs retry: {cleanup}"
                )),
            };
        }
        inner.snapshot().await
    }

    pub async fn remove(&self, service_id: String) -> Result<Snapshot, String> {
        let mut inner = self.0.lock().await;
        inner.admit().await?;
        if !inner.publications.contains_key(&service_id) {
            return Err("This service is no longer owned by the current window".into());
        }
        inner.retire(&service_id).await?;
        inner.snapshot().await
    }

    pub async fn connect_remote(&self, selected: RemoteTunnel) -> Result<Snapshot, String> {
        let mut inner = self.0.lock().await;
        inner.admit().await?;
        if inner.forward_operations.entries.len() >= MAX_FORWARDS {
            return Err("Close an existing local forward before opening another".into());
        }
        // Re-resolve the selected public record instead of admitting a stale list row.
        let remote = inner.discover().await?;
        if !remote.contains(&selected) {
            return Err(
                "This shared service changed or is no longer available. Refresh the list".into(),
            );
        }
        inner.open_forward(selected).await?;
        inner.snapshot().await
    }

    pub async fn close_forward(&self, id: String) -> Result<Snapshot, String> {
        let mut inner = self.0.lock().await;
        inner.admit().await?;
        inner.close_operation(&id).await?;
        inner.snapshot().await
    }

    pub async fn retry_forward(&self, id: String) -> Result<Snapshot, String> {
        let mut inner = self.0.lock().await;
        inner.admit().await?;
        inner.retry_operation(&id).await?;
        inner.snapshot().await
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let mut inner = self.0.lock().await;
        inner.closing = true;
        inner.join_pending_write().await?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        inner.check_account().await?;
        let mut errors = Vec::new();
        let forwards = inner
            .forward_operations
            .entries
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in forwards {
            if std::time::Instant::now() >= deadline {
                errors.push("Local forward close was not confirmed; Provider shutdown must finish session cleanup".into());
                break;
            }
            match inner.close_operation(&id).await {
                Ok(()) => {}
                Err(error) => {
                    errors.push(error);
                    break;
                }
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        let publications = inner.publications.keys().cloned().collect::<Vec<_>>();
        for id in publications {
            if std::time::Instant::now() >= deadline {
                errors.push(
                    "Remaining tunnel cleanup is retained for the next Provider session".into(),
                );
                break;
            }
            if let Err(error) = inner.retire_until(&id, Some(deadline)).await {
                errors.push(error);
                break;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Inner {
    async fn check_account(&self) -> Result<(), String> {
        let (account_id, _) = self.client.identity().await.map_err(describe)?;
        if account_id == self.account_id {
            Ok(())
        } else {
            Err("The Provider account changed; this tunnel workspace is no longer current".into())
        }
    }

    async fn admit(&self) -> Result<(), String> {
        if self.closing {
            return Err("Tunnels are closing".into());
        }
        self.check_account().await
    }

    async fn join_pending_write(&mut self) -> Result<(), String> {
        if let Some(write) = self.store.pending_write.as_mut() {
            let result = write
                .await
                .map_err(|_| "Tunnel storage worker stopped".to_owned());
            self.store.pending_write = None;
            result??;
        }
        Ok(())
    }

    async fn save(&mut self) -> Result<(), String> {
        let ledger = Ledger {
            schema: self.forward_operations.format_version(),
            account_id: self.account_id.clone(),
            device_id: self.device_id.clone(),
            publications: self.publications.values().cloned().collect(),
            forward_operations: self.forward_operations.clone(),
        };
        let bytes =
            serde_json::to_vec(&ledger).map_err(|_| "Could not encode tunnel state".to_owned())?;
        if bytes.len() as u64 > MAX_LEDGER_BYTES {
            return Err("Tunnel state is too large".into());
        }
        let root = self.store.root.clone();
        // A cancelled UI future does not abandon or overlap the prior write.
        // The worker also owns the file lock until its actual filesystem work ends.
        self.join_pending_write().await?;
        let lock = Arc::clone(&self.store._lock);
        self.store.pending_write = Some(tokio::task::spawn_blocking(move || {
            let _owned_lock = lock;
            save_bytes(&root, &bytes)
        }));
        let result = self
            .store
            .pending_write
            .as_mut()
            .expect("owned write")
            .await
            .map_err(|_| "Tunnel storage worker stopped".to_owned());
        self.store.pending_write = None;
        result?
    }

    async fn publish_one(&self, publication: &Publication) -> Result<(), String> {
        let owned = &publication.owned;
        let remote = &publication.descriptor.remote;
        self.client
            .register_tunnel(
                &remote.tunnel_id,
                &owned.name,
                owned.transport,
                &owned.host,
                owned.port,
            )
            .await
            .map_err(describe)?;
        let resource = descriptor_resource(remote);
        self.client
            .register_resource(
                &resource,
                &owned.name,
                ResourceKind::KeyValue,
                BTreeMap::from([
                    ("kind".into(), "centeral.tunnel".into()),
                    ("schema".into(), "1".into()),
                ]),
            )
            .await
            .map_err(describe)?;
        if let Some(group_id) = &owned.group_id {
            self.client
                .set_tunnel_access(
                    &remote.tunnel_id,
                    Target::Group {
                        group_id: group_id.clone(),
                    },
                    true,
                )
                .await
                .map_err(describe)?;
            self.client
                .share_resource(group_id, &resource)
                .await
                .map_err(describe)?;
        }
        self.client
            .kv_put(
                &resource,
                DESCRIPTOR_KEY,
                encode_descriptor(&publication.descriptor)?,
            )
            .await
            .map_err(describe)
    }

    async fn retire(&mut self, id: &str) -> Result<(), String> {
        self.retire_until(id, None).await
    }

    async fn retire_until(
        &mut self,
        id: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), String> {
        let Some(publication) = self.publications.get(id).cloned() else {
            return Ok(());
        };
        // These IDs were generated and journalled by this feature, never inferred from a shared row.
        let result = async {
            check_cleanup_deadline(deadline)?;
            close_result(self.client.remove_tunnel(&publication.descriptor.remote.tunnel_id).await)?;
            let mut inactive = publication.descriptor.clone();
            inactive.active = false;
            let resource = descriptor_resource(&inactive.remote);
            check_cleanup_deadline(deadline)?;
            close_result(self.client.kv_put(&resource, DESCRIPTOR_KEY, encode_descriptor(&inactive)?).await)?;
            let warning = if let Some(group_id) = &publication.owned.group_id {
                check_cleanup_deadline(deadline)?;
                match self.client.unshare_resource(group_id, &resource).await {
                    Err(centeral_sdk::Error::Rejected { code, .. }) if code == "permission_denied" =>
                        Some("Service closed; its inactive catalog remains shared because group access changed. Manage sharing in Integrations.".to_owned()),
                    result => { close_result(result)?; None }
                }
            } else { None };
            Ok::<_, String>(warning)
        }.await;
        match result {
            Ok(warning) => {
                self.publications.remove(id);
                if let Err(error) = self.save().await {
                    let mut retained = publication;
                    retained.owned.active = false;
                    retained.owned.cleanup_error = Some(error.clone());
                    self.publications.insert(id.to_owned(), retained);
                    return Err(error);
                }
                if let Some(warning) = warning {
                    if self.notices.len() == 16 {
                        self.notices.remove(0);
                    }
                    self.notices.push(warning);
                }
                Ok(())
            }
            Err(error) => {
                if let Some(retained) = self.publications.get_mut(id) {
                    retained.owned.active = false;
                    retained.owned.cleanup_error = Some(error.clone());
                }
                match self.save().await {
                    Ok(()) => Err(error),
                    Err(save) => Err(format!("{error}; could not save cleanup status: {save}")),
                }
            }
        }
    }

    async fn discover(&self) -> Result<Vec<RemoteTunnel>, String> {
        let resources = self.client.list_resources().await.map_err(describe)?;
        let mut remote = Vec::new();
        for resource in resources {
            if !is_descriptor_resource(&resource) {
                continue;
            }
            let value = match self
                .client
                .kv_get_snapshot_range(
                    &resource.key.resource_id,
                    DESCRIPTOR_KEY,
                    0,
                    DESCRIPTOR_LIMIT,
                    None,
                )
                .await
            {
                Ok(value) => value,
                Err(error) if missing_or_unshared(&error) => continue,
                Err(error) => return Err(describe(error)),
            };
            if value.total_size > u64::from(DESCRIPTOR_LIMIT) {
                continue;
            }
            let Some(bytes) = value.value else {
                continue;
            };
            if bytes.len() as u64 != value.total_size {
                continue;
            }
            let Some(descriptor) = decode_descriptor(&resource, &bytes) else {
                continue;
            };
            if descriptor.active
                && !(descriptor.remote.account_id == self.account_id
                    && descriptor.remote.device_id == self.device_id)
            {
                remote.push(descriptor.remote);
            }
        }
        remote.sort_by(|left, right| {
            left.display_name
                .to_lowercase()
                .cmp(&right.display_name.to_lowercase())
                .then_with(|| left.account_id.cmp(&right.account_id))
                .then_with(|| left.device_id.cmp(&right.device_id))
                .then_with(|| left.service_id.cmp(&right.service_id))
        });
        remote.dedup();
        Ok(remote)
    }

    async fn snapshot(&mut self) -> Result<Snapshot, String> {
        let mut warnings = self.notices.clone();
        if let Err(error) = self.poll_operations().await {
            warnings.push(error);
        }
        let groups = match self.client.groups().await {
            Ok(groups) => groups
                .into_iter()
                .filter(|group| {
                    group.members.iter().any(|member| {
                        member.public_key == self.account_id && member.role == GroupRole::Admin
                    })
                })
                .collect(),
            Err(error) => {
                warnings.push(describe(error));
                Vec::new()
            }
        };
        let remote = match self.discover().await {
            Ok(remote) => remote,
            Err(error) => {
                warnings.push(error);
                Vec::new()
            }
        };
        Ok(Snapshot {
            groups,
            remote,
            owned: self
                .publications
                .values()
                .map(|p| p.owned.clone())
                .collect(),
            forwards: self.forward_operations.rows(),
            warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        })
    }
}

impl Store {
    fn open(root: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&root)
            .map_err(|error| format!("Create tunnel settings: {error}"))?;
        if !std::fs::symlink_metadata(&root)
            .map_err(|e| e.to_string())?
            .is_dir()
        {
            return Err("Tunnel settings must be an ordinary directory".into());
        }
        let lock_path = root.join("owner.lock");
        reject_link(&lock_path)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(lock_path)
            .map_err(|error| format!("Open tunnel owner lock: {error}"))?;
        lock.try_lock()
            .map_err(|_| "Tunnels are already open in another Centeral window".to_owned())?;
        let path = root.join("owned.json");
        reject_link(&path)?;
        let loaded = match File::open(&path) {
            Ok(file) => {
                if file.metadata().map_err(|e| e.to_string())?.len() > MAX_LEDGER_BYTES {
                    return Err("Tunnel recovery state is too large".into());
                }
                let mut bytes = Vec::new();
                file.take(MAX_LEDGER_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                if bytes.len() as u64 > MAX_LEDGER_BYTES {
                    return Err("Tunnel recovery state is too large".into());
                }
                Some(serde_json::from_slice(&bytes).map_err(|_| {
                    "Tunnel recovery state is unreadable; it has been preserved".to_owned()
                })?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("Read tunnel recovery state: {error}")),
        };
        Ok(Self {
            root,
            _lock: Arc::new(lock),
            pending_write: None,
            loaded,
        })
    }
}

fn reject_link(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            Err("Tunnel settings contain a non-file entry".into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn save_bytes(root: &Path, bytes: &[u8]) -> Result<(), String> {
    let destination = root.join("owned.json");
    reject_link(&destination)?;
    let temporary = root.join(format!(
        ".owned-{}.tmp",
        hex::encode(rand::random::<[u8; 16]>())
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(&temporary, &destination).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        File::open(root)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("Save tunnel recovery state: {error}"))
}

fn validate_ledger(ledger: &Ledger, account: &str, device: &str) -> Result<(), String> {
    if !matches!(ledger.schema, 1 | 2)
        || ledger.schema != ledger.forward_operations.format_version()
        || ledger.account_id != account
        || ledger.device_id != device
        || ledger.publications.len() > MAX_OWNED
    {
        return Err("Tunnel recovery state belongs to a different account or device".into());
    }
    ledger.forward_operations.validate(account)?;
    let mut seen = std::collections::BTreeSet::new();
    for publication in &ledger.publications {
        let remote = &publication.descriptor.remote;
        if publication.descriptor.schema != 1
            || !valid_remote(remote)
            || remote.account_id != account
            || remote.device_id != device
            || publication.owned.service_id != remote.service_id
            || publication.owned.transport != remote.transport
            || publication.owned.name != remote.display_name
            || !seen.insert(remote.service_id.clone())
        {
            return Err("Tunnel recovery state is invalid; it has been preserved".into());
        }
    }
    Ok(())
}

fn validate_publish(input: &Publish) -> Result<(), String> {
    if !valid_name(input.name.trim()) {
        return Err("Enter a service name of 1 to 240 characters, within 256 UTF-8 bytes".into());
    }
    let host = input.host.trim();
    if host.is_empty()
        || host.len() > 253
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
        || input.port == 0
    {
        return Err("Enter a host and a port from 1 to 65535".into());
    }
    if input
        .group_id
        .as_ref()
        .is_some_and(|group| group.trim().is_empty())
    {
        return Err("Choose a group or share with your own devices only".into());
    }
    Ok(())
}

fn is_descriptor_resource(resource: &ResourceRecord) -> bool {
    resource.key.app_id == APP_ID
        && resource.kind == ResourceKind::KeyValue
        && resource
            .metadata
            .get("kind")
            .is_some_and(|kind| kind == "centeral.tunnel")
        && resource
            .metadata
            .get("schema")
            .is_some_and(|schema| schema == "1")
}

fn descriptor_resource(remote: &RemoteTunnel) -> String {
    format!("tunnels/{}/{}", remote.device_id, remote.service_id)
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.chars().count() <= 240
        && !value.chars().any(char::is_control)
}

fn valid_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_device_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_remote(remote: &RemoteTunnel) -> bool {
    valid_hex(&remote.account_id, 64)
        && valid_device_segment(&remote.device_id)
        && valid_hex(&remote.service_id, 32)
        && valid_hex(&remote.tunnel_id, 32)
        && valid_name(&remote.display_name)
}

fn decode_descriptor(resource: &ResourceRecord, bytes: &[u8]) -> Option<Descriptor> {
    if !is_descriptor_resource(resource) || bytes.len() > DESCRIPTOR_LIMIT as usize {
        return None;
    }
    let descriptor: Descriptor = serde_json::from_slice(bytes).ok()?;
    (descriptor.schema == 1
        && valid_remote(&descriptor.remote)
        && descriptor_resource(&descriptor.remote) == resource.key.resource_id)
        .then_some(descriptor)
}

fn encode_descriptor(descriptor: &Descriptor) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(descriptor)
        .map_err(|_| "Could not encode tunnel descriptor".to_owned())?;
    if bytes.len() > DESCRIPTOR_LIMIT as usize {
        return Err("Tunnel descriptor is too large".into());
    }
    Ok(bytes)
}

fn missing_or_unshared(error: &centeral_sdk::Error) -> bool {
    matches!(error, centeral_sdk::Error::Rejected { code, .. }
        if matches!(code.as_str(), "not_found" | "permission_denied" | "resource_not_found"))
}

fn close_result(result: centeral_sdk::Result<()>) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(centeral_sdk::Error::Rejected { code, .. })
            if matches!(code.as_str(), "not_found" | "resource_not_found") =>
        {
            Ok(())
        }
        Err(error) => Err(describe(error)),
    }
}

fn describe(error: centeral_sdk::Error) -> String {
    if matches!(&error, centeral_sdk::Error::Rejected { code, message }
        if code == "terminal_admission" && message == "terminal admission timed out")
    {
        "Tunnel connection timed out.".into()
    } else {
        error.to_string()
    }
}

fn check_cleanup_deadline(deadline: Option<std::time::Instant>) -> Result<(), String> {
    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
        Err("Remaining publication cleanup is saved for retry".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "tunnels_core_provider_tests.rs"]
pub(super) mod provider_regressions;

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::ResourceKey;

    fn descriptor() -> Descriptor {
        Descriptor {
            schema: 1,
            remote: RemoteTunnel {
                account_id: "a".repeat(64),
                device_id: "device_One-2".into(),
                service_id: "b".repeat(32),
                tunnel_id: "c".repeat(32),
                display_name: "Development API".into(),
                transport: TunnelTransport::Tcp,
            },
            active: true,
        }
    }

    fn resource(value: &Descriptor) -> ResourceRecord {
        ResourceRecord {
            key: ResourceKey {
                app_id: APP_ID.into(),
                resource_id: descriptor_resource(&value.remote),
            },
            display_name: value.remote.display_name.clone(),
            kind: ResourceKind::KeyValue,
            public_key: "unrelated-resource-key".into(),
            metadata: BTreeMap::from([
                ("kind".into(), "centeral.tunnel".into()),
                ("schema".into(), "1".into()),
            ]),
        }
    }

    #[test]
    fn timeout_feedback_is_specific_to_the_known_admission_failure() {
        for (code, message, expected) in [
            (
                "terminal_admission",
                "terminal admission timed out",
                Some("Tunnel connection timed out."),
            ),
            ("terminal_admission", "terminal admission cancelled", None),
            ("network", "terminal admission timed out", None),
        ] {
            let error = centeral_sdk::Error::Rejected {
                code: code.into(),
                message: message.into(),
            };
            let original = error.to_string();
            assert_eq!(
                describe(error),
                expected.map(str::to_owned).unwrap_or(original)
            );
        }
    }

    #[test]
    fn descriptor_wire_matches_android_and_omits_private_endpoint() {
        let value = descriptor();
        let bytes = encode_descriptor(&value).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["schema"], 1);
        assert_eq!(json["transport"], "tcp");
        assert_eq!(json["active"], true);
        assert!(json.get("host").is_none() && json.get("port").is_none());
        assert_eq!(decode_descriptor(&resource(&value), &bytes), Some(value));
    }

    #[test]
    fn catalog_rejects_mismatched_identity_and_incomplete_bytes() {
        let value = descriptor();
        let bytes = encode_descriptor(&value).unwrap();
        let mut wrong = resource(&value);
        wrong.key.resource_id.push_str("/other");
        assert!(decode_descriptor(&wrong, &bytes).is_none());
        wrong = resource(&value);
        wrong.key.app_id = "another.app".into();
        assert!(decode_descriptor(&wrong, &bytes).is_none());
        assert!(decode_descriptor(&resource(&value), &bytes[..bytes.len() - 1]).is_none());
        assert!(
            decode_descriptor(
                &resource(&value),
                &vec![b' '; DESCRIPTOR_LIMIT as usize + 1]
            )
            .is_none()
        );
    }

    #[test]
    fn ledger_cannot_retire_another_account_or_device() {
        let value = descriptor();
        let owned = OwnedTunnel {
            service_id: value.remote.service_id.clone(),
            name: value.remote.display_name.clone(),
            host: "127.0.0.1".into(),
            port: 8080,
            transport: TunnelTransport::Tcp,
            group_id: None,
            active: true,
            cleanup_error: None,
        };
        let ledger = Ledger {
            schema: 1,
            account_id: value.remote.account_id.clone(),
            device_id: value.remote.device_id.clone(),
            forward_operations: ForwardJournal::default(),
            publications: vec![Publication {
                owned,
                descriptor: value,
            }],
        };
        assert!(validate_ledger(&ledger, &ledger.account_id, &ledger.device_id).is_ok());
        assert!(validate_ledger(&ledger, &"d".repeat(64), &ledger.device_id).is_err());
        assert!(validate_ledger(&ledger, &ledger.account_id, "other-device").is_err());
    }

    #[test]
    fn publication_validation_rejects_invalid_port_and_empty_host_before_mutation() {
        let mut value = Publish {
            name: "API".into(),
            host: "localhost".into(),
            port: 8080,
            transport: TunnelTransport::Tcp,
            group_id: None,
        };
        assert!(validate_publish(&value).is_ok());
        value.port = 0;
        assert!(validate_publish(&value).is_err());
        value.port = 8080;
        value.host = " ".into();
        assert!(validate_publish(&value).is_err());
    }

    #[test]
    fn publication_name_respects_provider_utf8_byte_limit() {
        assert!(valid_name(&"é".repeat(128)));
        assert!(!valid_name(&"é".repeat(129)));
        assert!(!valid_name(&"a".repeat(241)));
    }

    #[test]
    fn owner_lock_serializes_windows_and_journal_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let first = Store::open(dir.path().to_path_buf()).unwrap();
        assert!(Store::open(dir.path().to_path_buf()).is_err());
        let ledger = Ledger {
            schema: 1,
            account_id: "a".repeat(64),
            device_id: "device".into(),
            publications: Vec::new(),
            forward_operations: ForwardJournal::default(),
        };
        save_bytes(dir.path(), &serde_json::to_vec(&ledger).unwrap()).unwrap();
        drop(first);
        let reopened = Store::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(reopened.loaded.unwrap().account_id, ledger.account_id);
    }
}
