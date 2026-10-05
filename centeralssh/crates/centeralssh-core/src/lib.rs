//! Shared service directory and forwarding logic for CenteralSSH clients.

#![forbid(unsafe_code)]

use centeral_sdk::Client;
use centeral_sdk::protocol::{
    GroupRecord, LocalForwardRecord, ResourceKind, Target, TunnelTransport,
};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

pub const APP_ID: &str = "com.smallthingz.centeralssh";
const RECORD_KEY: &str = "service";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Centeral is not running or this device is not signed in")]
    CenteralUnavailable,
    #[error("Centeral rejected the operation: {0}")]
    Centeral(String),
    #[error("shell service does not exist: {0}")]
    UnknownService(String),
    #[error("invalid local shell endpoint")]
    InvalidEndpoint,
    #[error("configuration error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub service_id: String,
    pub name: String,
    pub account_id: String,
    pub device_id: String,
    pub device_name: String,
    pub tunnel_id: String,
    pub active: bool,
    pub updated_at: u64,
    #[serde(default)]
    pub group_ids: Vec<String>,
}

impl HostRecord {
    pub fn target(&self, local_account_id: &str) -> Target {
        if self.account_id == local_account_id {
            Target::device(self.device_id.clone())
        } else {
            Target::Account {
                public_key: self.account_id.clone(),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
struct Config {
    services: Vec<ServiceConfig>,
}

struct ConfigTransaction {
    root: PathBuf,
    _lock: File,
    config: Config,
    original: Config,
}

impl ConfigTransaction {
    async fn begin(root: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join("config.lock"))
                .map_err(config_error)?;
            lock.lock().map_err(config_error)?;
            let config = read_config(&root)?;
            Ok(Self {
                root,
                _lock: lock,
                original: config.clone(),
                config,
            })
        })
        .await
        .map_err(config_error)?
    }

    // Transfer the lock into the write task so cancellation cannot unlock an in-flight commit.
    async fn persist(self) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let mut transaction = self;
            if transaction.config != transaction.original {
                let bytes = serde_json::to_vec_pretty(&transaction.config).map_err(config_error)?;
                let temp = transaction
                    .root
                    .join(format!("config.{}.tmp", SshEngine::new_service_id()));
                let result: Result<()> = (|| {
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&temp)
                        .map_err(config_error)?;
                    file.write_all(&bytes).map_err(config_error)?;
                    file.sync_all().map_err(config_error)?;
                    std::fs::rename(&temp, transaction.root.join("config.json"))
                        .map_err(config_error)?;
                    #[cfg(unix)]
                    File::open(&transaction.root)
                        .and_then(|directory| directory.sync_all())
                        .map_err(config_error)?;
                    Ok(())
                })();
                if result.is_err() {
                    let _ = std::fs::remove_file(&temp);
                }
                result?;
                transaction.original = transaction.config.clone();
            }
            Ok(transaction)
        })
        .await
        .map_err(config_error)?
    }
}

fn config_error(error: impl std::fmt::Display) -> Error {
    Error::Config(error.to_string())
}

fn read_config(root: &std::path::Path) -> Result<Config> {
    match std::fs::read(root.join("config.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(config_error),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(config_error(error)),
    }
}

pub struct SshEngine {
    root: PathBuf,
    endpoint: Option<PathBuf>,
    config: Config,
}

impl SshEngine {
    pub fn open_default() -> Result<Self> {
        let root = ProjectDirs::from("com", "SmallThingz", "CenteralSSH")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".centeralssh"));
        Self::open_inner(root, None)
    }

    pub fn open(root: PathBuf) -> Result<Self> {
        Self::open_inner(root, None)
    }

    pub fn open_with_endpoint(root: PathBuf, endpoint: PathBuf) -> Result<Self> {
        Self::open_inner(root, Some(endpoint))
    }

    fn open_inner(root: PathBuf, endpoint: Option<PathBuf>) -> Result<Self> {
        std::fs::create_dir_all(&root).map_err(|e| Error::Config(e.to_string()))?;
        let config = read_config(&root)?;
        Ok(Self {
            root,
            endpoint,
            config,
        })
    }

    pub fn services(&self) -> &[ServiceConfig] {
        &self.config.services
    }

    pub async fn retarget_services(&mut self, host: &str, port: u16) -> Result<()> {
        if host.trim().is_empty() || port == 0 {
            return Err(Error::InvalidEndpoint);
        }
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        for service in transaction
            .config
            .services
            .iter_mut()
            .filter(|service| service.enabled)
        {
            service.host = host.trim().into();
            service.port = port;
        }
        self.config = transaction.persist().await?.config;
        Ok(())
    }

    pub async fn add_service(
        &mut self,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        group_ids: Vec<String>,
    ) -> Result<ServiceConfig> {
        self.add_or_update_service(&Self::new_service_id(), name, host, port, group_ids)
            .await
    }

    pub fn new_service_id() -> String {
        hex::encode(rand::random::<[u8; 16]>())
    }

    /// Retry one accepted publication using the same locally allocated identity.
    pub async fn add_or_update_service(
        &mut self,
        id: &str,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        group_ids: Vec<String>,
    ) -> Result<ServiceConfig> {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Config("invalid shell service identity".into()));
        }
        let host = host.into();
        if host.trim().is_empty() || port == 0 {
            return Err(Error::InvalidEndpoint);
        }
        let name = name.into();
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let service = ServiceConfig {
            id: id.into(),
            name: if name.trim().is_empty() {
                transaction
                    .config
                    .services
                    .iter()
                    .find(|service| service.id == id)
                    .map(|service| service.name.clone())
                    .unwrap_or_else(|| fallback_name(&name))
            } else {
                name.trim().into()
            },
            host: host.trim().into(),
            port,
            group_ids,
            enabled: true,
        };
        if let Some(existing) = transaction
            .config
            .services
            .iter_mut()
            .find(|service| service.id == id)
        {
            *existing = service.clone();
        } else {
            transaction.config.services.push(service.clone());
        }
        self.config = transaction.persist().await?.config;
        Ok(service)
    }

    pub async fn remove_service(&mut self, id: &str) -> Result<()> {
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let service = transaction
            .config
            .services
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| Error::UnknownService(id.into()))?;
        transaction
            .config
            .services
            .iter_mut()
            .find(|service| service.id == id)
            .unwrap()
            .enabled = false;
        transaction = transaction.persist().await?;
        self.config = transaction.config.clone();
        let client = self.client().await?;
        register(&client).await?;
        self.unpublish_one(&client, &service).await?;
        transaction
            .config
            .services
            .retain(|service| service.id != id);
        self.config = transaction.persist().await?.config;
        Ok(())
    }

    pub async fn publish_all(&mut self) -> Result<()> {
        let transaction = ConfigTransaction::begin(self.root.clone()).await?;
        self.config = transaction.config.clone();
        let client = self.client().await?;
        register(&client).await?;
        let groups = if transaction
            .config
            .services
            .iter()
            .any(|service| service.enabled)
        {
            client.groups().await.map_err(centeral_error)?
        } else {
            Vec::new()
        };
        for service in &transaction.config.services {
            if service.enabled {
                self.publish_one(&client, &groups, service).await?;
            } else {
                self.unpublish_one(&client, service).await?;
            }
        }
        Ok(())
    }

    async fn unpublish_one(&self, client: &Client, service: &ServiceConfig) -> Result<()> {
        let record = self.local_record(client, service, false).await?;
        publish_record(client, &record).await?;
        if client
            .tunnels()
            .await
            .map_err(centeral_error)?
            .iter()
            .any(|tunnel| tunnel.id == service.id)
        {
            client
                .remove_tunnel(&service.id)
                .await
                .map_err(centeral_error)?;
        }
        Ok(())
    }

    pub async fn groups(&self) -> Result<Vec<GroupRecord>> {
        let client = self.client().await?;
        register(&client).await?;
        client.groups().await.map_err(centeral_error)
    }

    pub async fn discover(&self) -> Result<Vec<HostRecord>> {
        let client = self.client().await?;
        register(&client).await?;
        let identity = client.identity().await.map_err(centeral_error)?;
        let current = client
            .devices()
            .await
            .map_err(centeral_error)?
            .into_iter()
            .find(|d| d.current)
            .map(|d| d.id);
        let mut hosts = Vec::new();
        for resource in client.list_resources().await.map_err(centeral_error)? {
            if resource.key.app_id != APP_ID || resource.kind != ResourceKind::KeyValue {
                continue;
            }
            let Some(bytes) = client
                .kv_get(&resource.key.resource_id, RECORD_KEY)
                .await
                .map_err(centeral_error)?
            else {
                continue;
            };
            let Ok(record) = serde_json::from_slice::<HostRecord>(&bytes) else {
                continue;
            };
            if record.active && current.as_deref() != Some(record.device_id.as_str()) {
                hosts.push(record);
            }
        }
        hosts.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.device_name.cmp(&b.device_name))
        });
        hosts.dedup_by(|a, b| {
            a.service_id == b.service_id
                && a.device_id == b.device_id
                && a.account_id == b.account_id
        });
        let _ = identity;
        Ok(hosts)
    }

    pub async fn connect(&self, host: &HostRecord) -> Result<LocalForwardRecord> {
        let client = self.client().await?;
        register(&client).await?;
        let (local_account_id, _) = client.identity().await.map_err(centeral_error)?;
        client
            .open_local_tcp_forward(host.target(&local_account_id), &host.tunnel_id)
            .await
            .map_err(centeral_error)
    }

    pub async fn close_forward(&self, id: &str) -> Result<()> {
        let result = self.client().await?.close_local_forward(id).await;
        match result {
            Ok(()) => Ok(()),
            Err(centeral_sdk::Error::Rejected { code, .. }) if code == "not_found" => Ok(()),
            Err(error) => Err(centeral_error(error)),
        }
    }

    async fn publish_one(
        &self,
        client: &Client,
        groups: &[GroupRecord],
        service: &ServiceConfig,
    ) -> Result<()> {
        client
            .register_tunnel(
                &service.id,
                &service.name,
                TunnelTransport::Tcp,
                &service.host,
                service.port,
            )
            .await
            .map_err(centeral_error)?;
        let selected = service.group_ids.iter().cloned().collect::<BTreeSet<_>>();
        for group in groups {
            client
                .set_tunnel_access(
                    &service.id,
                    Target::Group {
                        group_id: group.id.clone(),
                    },
                    selected.contains(&group.id),
                )
                .await
                .map_err(centeral_error)?;
        }
        let record = self.local_record(client, service, service.enabled).await?;
        let resource_id = record_resource(&record);
        client
            .register_resource(
                &resource_id,
                &service.name,
                ResourceKind::KeyValue,
                BTreeMap::from([
                    ("centeralssh.kind".into(), "host".into()),
                    ("centeralssh.device_id".into(), record.device_id.clone()),
                ]),
            )
            .await
            .map_err(centeral_error)?;
        for group in groups {
            let shared = group
                .resources
                .iter()
                .any(|key| key.app_id == APP_ID && key.resource_id == resource_id);
            let wanted = selected.contains(&group.id);
            if wanted && !shared {
                client
                    .share_resource(&group.id, &resource_id)
                    .await
                    .map_err(centeral_error)?;
            }
            if !wanted && shared {
                client
                    .unshare_resource(&group.id, &resource_id)
                    .await
                    .map_err(centeral_error)?;
            }
        }
        publish_record(client, &record).await
    }

    async fn local_record(
        &self,
        client: &Client,
        service: &ServiceConfig,
        active: bool,
    ) -> Result<HostRecord> {
        let (account_id, _) = client.identity().await.map_err(centeral_error)?;
        let device = client
            .devices()
            .await
            .map_err(centeral_error)?
            .into_iter()
            .find(|d| d.current)
            .ok_or_else(|| Error::Config("Centeral has no current device".into()))?;
        Ok(HostRecord {
            service_id: service.id.clone(),
            name: service.name.clone(),
            account_id,
            device_id: device.id,
            device_name: device.name,
            tunnel_id: service.id.clone(),
            active,
            updated_at: unix_millis(),
            group_ids: service.group_ids.clone(),
        })
    }

    async fn client(&self) -> Result<Client> {
        match &self.endpoint {
            Some(path) => Client::connect_to(APP_ID, path).await,
            None => Client::connect(APP_ID).await,
        }
        .map_err(|_| Error::CenteralUnavailable)
    }
}

async fn register(client: &Client) -> Result<()> {
    client
        .register_app("CenteralSSH", Vec::new())
        .await
        .map(|_| ())
        .map_err(centeral_error)
}

async fn publish_record(client: &Client, record: &HostRecord) -> Result<()> {
    let id = record_resource(record);
    client
        .register_resource(&id, &record.name, ResourceKind::KeyValue, BTreeMap::new())
        .await
        .map_err(centeral_error)?;
    client
        .kv_put(
            &id,
            RECORD_KEY,
            serde_json::to_vec(record).map_err(|e| Error::Config(e.to_string()))?,
        )
        .await
        .map_err(centeral_error)
}

fn record_resource(record: &HostRecord) -> String {
    format!("hosts/{}/{}", record.device_id, record.service_id)
}

fn fallback_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        format!("Shell {}", &hex::encode(rand::random::<[u8; 4]>())[..6])
    } else {
        name.into()
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or_default()
}

fn centeral_error(error: centeral_sdk::Error) -> Error {
    Error::Centeral(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_names_get_a_readable_fallback() {
        assert!(fallback_name("  ").starts_with("Shell "));
    }

    #[test]
    fn own_hosts_route_to_the_exact_device() {
        let host = HostRecord {
            service_id: "ssh".into(),
            name: "Dev".into(),
            account_id: "aa".into(),
            device_id: "bb".into(),
            device_name: "Laptop".into(),
            tunnel_id: "ssh".into(),
            active: true,
            updated_at: 0,
            group_ids: vec![],
        };
        assert_eq!(host.target("aa"), Target::device("bb"));
        assert_eq!(
            host.target("cc"),
            Target::Account {
                public_key: "aa".into()
            }
        );
    }

    #[tokio::test]
    async fn rejects_an_invalid_endpoint() {
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        assert!(engine.add_service("", "", 0, vec![]).await.is_err());
    }

    #[tokio::test]
    async fn retrying_a_publication_preserves_one_service_and_its_blank_name() {
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        let id = SshEngine::new_service_id();
        let first = engine
            .add_or_update_service(&id, "", "127.0.0.1", 1234, vec![])
            .await
            .unwrap();
        let retry = engine
            .add_or_update_service(&id, "", "127.0.0.1", 5678, vec!["group".into()])
            .await
            .unwrap();
        assert_eq!(first.id, retry.id);
        assert_eq!(first.name, retry.name);
        assert_eq!(engine.services().len(), 1);
        let reopened = SshEngine::open(root.path().into()).unwrap();
        assert_eq!(reopened.services(), &[retry]);
    }

    #[tokio::test]
    async fn stale_engines_update_distinct_services_without_losing_either_commit() {
        let root = tempfile::tempdir().unwrap();
        let mut first = SshEngine::open(root.path().into()).unwrap();
        let mut second = SshEngine::open(root.path().into()).unwrap();
        let first_id = SshEngine::new_service_id();
        let second_id = SshEngine::new_service_id();
        let (left, right) = tokio::join!(
            first.add_or_update_service(&first_id, "First", "127.0.0.1", 1001, vec![]),
            second.add_or_update_service(&second_id, "Second", "127.0.0.1", 1002, vec![]),
        );
        left.unwrap();
        right.unwrap();
        let config = SshEngine::open(root.path().into()).unwrap();
        assert_eq!(config.services().len(), 2);
        assert!(
            config
                .services()
                .iter()
                .any(|service| service.id == first_id)
        );
        assert!(
            config
                .services()
                .iter()
                .any(|service| service.id == second_id)
        );
    }

    #[tokio::test]
    async fn contended_lock_does_not_block_the_runtime_and_unchanged_state_preserves_bytes() {
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        engine
            .add_service("First", "127.0.0.1", 1001, vec![])
            .await
            .unwrap();
        let config_path = root.path().join("config.json");
        let before = std::fs::read(&config_path).unwrap();
        let held = ConfigTransaction::begin(root.path().into()).await.unwrap();
        let transaction_root = root.path().to_path_buf();
        let waiter = tokio::spawn(async move { ConfigTransaction::begin(transaction_root).await });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::time::sleep(std::time::Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert!(!waiter.is_finished());
        drop(held);
        let acquired = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        acquired.persist().await.unwrap();
        assert_eq!(std::fs::read(config_path).unwrap(), before);
    }

    #[tokio::test]
    async fn unavailable_publication_and_invalid_retry_preserve_one_recoverable_identity() {
        let root = tempfile::tempdir().unwrap();
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("centeral.sock.json");
        let mut engine =
            SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
        let id = SshEngine::new_service_id();
        engine
            .add_or_update_service(&id, "Pending", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        assert!(engine.publish_all().await.is_err());
        let before = std::fs::read(root.path().join("config.json")).unwrap();
        assert!(
            engine
                .add_or_update_service(&id, "Invalid", "", 0, vec![])
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(root.path().join("config.json")).unwrap(),
            before
        );
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        engine
            .add_or_update_service(&id, "x".repeat(257), "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        assert!(engine.publish_all().await.is_err());
        engine
            .add_or_update_service(&id, "Recovered", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        engine.publish_all().await.unwrap();
        let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        let tunnels = client.tunnels().await.unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, id);
        assert_eq!(engine.services().len(), 1);
        server_task.abort();
    }

    #[tokio::test]
    async fn concurrent_remove_and_update_cannot_resurrect_a_removed_service() {
        let root = tempfile::tempdir().unwrap();
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("centeral.sock.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let mut setup =
            SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
        let removed = setup
            .add_service("Removed", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        let kept = setup
            .add_service("Kept", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        setup.publish_all().await.unwrap();
        let mut remover =
            SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
        let mut updater =
            SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
        let (removal, update) = tokio::join!(
            remover.remove_service(&removed.id),
            updater.add_or_update_service(&kept.id, "Updated", "127.0.0.1", 2222, vec![]),
        );
        removal.unwrap();
        update.unwrap();
        let config = SshEngine::open(root.path().into()).unwrap();
        assert_eq!(config.services().len(), 1);
        assert_eq!(config.services()[0].id, kept.id);
        assert_eq!(config.services()[0].name, "Updated");
        // Even a publisher created before removal must reload, not recreate its stale tunnel.
        setup.publish_all().await.unwrap();
        let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        let tunnels = client.tunnels().await.unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, kept.id);
        server_task.abort();
    }

    #[tokio::test]
    async fn failed_removal_stays_pending_and_a_later_publication_never_reenables_it() {
        let root = tempfile::tempdir().unwrap();
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("centeral.sock.json");
        let mut engine =
            SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
        let pending = engine
            .add_service("Pending", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        assert!(engine.remove_service(&pending.id).await.is_err());
        assert!(!SshEngine::open(root.path().into()).unwrap().services()[0].enabled);
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        engine.publish_all().await.unwrap();
        let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        assert!(client.tunnels().await.unwrap().is_empty());
        engine.remove_service(&pending.id).await.unwrap();
        assert!(
            SshEngine::open(root.path().into())
                .unwrap()
                .services()
                .is_empty()
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn publishes_a_real_tunnel_and_group_shared_directory_record() {
        let provider = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("centeral.sock.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        client.register_app("CenteralSSH", vec![]).await.unwrap();
        let group = client.create_group("Engineering").await.unwrap();

        let config = tempfile::tempdir().unwrap();
        let mut engine =
            SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
        let exposed = engine
            .add_service("Build box", "127.0.0.1", 22, vec![group.id.clone()])
            .await
            .unwrap();
        engine.publish_all().await.unwrap();

        let tunnels = client.tunnels().await.unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, exposed.id);
        assert_eq!(
            tunnels[0].allowed,
            vec![Target::Group {
                group_id: group.id.clone()
            }]
        );
        let groups = client.groups().await.unwrap();
        assert!(groups[0].resources.iter().any(|key| key.app_id == APP_ID));
        let resources = client.list_resources().await.unwrap();
        let record = resources
            .iter()
            .find(|resource| resource.key.app_id == APP_ID)
            .unwrap();
        let bytes = client
            .kv_get(&record.key.resource_id, RECORD_KEY)
            .await
            .unwrap()
            .unwrap();
        let announcement: HostRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(announcement.name, "Build box");
        assert!(announcement.active);
        // Single-use forwards are automatically removed on completion; explicit cleanup is idempotent.
        engine.close_forward("already-completed").await.unwrap();
        server_task.abort();
    }
}
