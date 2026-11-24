//! Shared service directory and forwarding logic for CenteralSSH clients.

#![forbid(unsafe_code)]

#[cfg(test)]
mod lease_regressions;
mod publication_lease;
use publication_lease::PublicationLease;

use centeral_sdk::host_control::HostEndpoint;
use centeral_sdk::protocol::{
    GroupRecord, ResourceKind, Target, TunnelRetirement, TunnelTransport,
};
use centeral_sdk::{Client, OwnedLocalForward};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, OnceCell};

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeralssh";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeralssh.qa";
#[cfg(not(feature = "qa-app-id"))]
pub const APP_DISPLAY_NAME: &str = "CenteralSSH";
#[cfg(feature = "qa-app-id")]
pub const APP_DISPLAY_NAME: &str = "CenteralSSH QA";
const RECORD_KEY: &str = "service";
const MAX_SERVICE_NAME_BYTES: usize = 256;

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
    #[error("previous shell retirement is unconfirmed: {0}")]
    PublicationRetirementUnconfirmed(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Eligible publications succeeded; these saved intents still require their owner or review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublicationReport {
    pub skipped: Vec<String>,
    /// Previous publication cleanup failures after its local socket has closed.
    /// These are warnings about old work, not skipped current publications.
    pub cleanup_notices: Vec<String>,
}

impl PublicationReport {
    pub fn into_notices(self) -> Vec<String> {
        self.skipped
            .into_iter()
            .chain(self.cleanup_notices)
            .collect()
    }
}

/// Validate an optional draft name; blank names retain the generated-name behavior.
pub fn validate_service_name(name: &str) -> Result<()> {
    if name.trim().len() > MAX_SERVICE_NAME_BYTES {
        return Err(Error::Config(
            "shell name must be at most 256 UTF-8 bytes after trimming".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceOwner {
    pub account_id: String,
    pub device_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_protocol: Option<String>,
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub owner: Option<ServiceOwner>,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_protocol: Option<String>,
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
            Target::account_device(self.account_id.clone(), self.device_id.clone())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
struct Config {
    services: Vec<ServiceConfig>,
}

enum ServiceWrite {
    Upsert(Option<ServiceOwner>),
    InsertOwned(ServiceOwner),
}

struct ConfigTransaction {
    root: PathBuf,
    _lock: File,
    config: Config,
    original: Config,
}

impl ConfigTransaction {
    async fn begin(root: PathBuf) -> Result<Self> {
        let lock_path = root.join("config.lock");
        let lock = tokio::task::spawn_blocking(move || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path)
                .map_err(config_error)
        })
        .await
        .map_err(config_error)??;
        // Keep contention in this future: a canceled retry must not leave a
        // blocking worker waiting on another process's configuration lock.
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(config_error(error)),
            }
        }
        tokio::task::spawn_blocking(move || {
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
                    let mut options = OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    let permissions = {
                        use std::os::unix::fs::OpenOptionsExt;
                        // Keep replacement bytes private until the saved mode is restored.
                        // New configurations remain owner-only (subject to the user's umask).
                        options.mode(0o600);
                        match std::fs::metadata(transaction.root.join("config.json")) {
                            Ok(metadata) => Some(metadata.permissions()),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                            Err(error) => return Err(config_error(error)),
                        }
                    };
                    let mut file = options.open(&temp).map_err(config_error)?;
                    file.write_all(&bytes).map_err(config_error)?;
                    #[cfg(unix)]
                    if let Some(permissions) = permissions {
                        file.set_permissions(permissions).map_err(config_error)?;
                    }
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

async fn acquire_file_lease(root: PathBuf, key: PublicationKey) -> Result<Arc<PublicationLease>> {
    tokio::task::spawn_blocking(move || {
        PublicationLease::try_acquire(&root, (&key.0, &key.1, &key.2)).map(Arc::new)
    })
    .await
    .map_err(config_error)?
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

type PublicationKey = (String, String, String);

struct RuntimePublication {
    client: Arc<Client>,
    endpoint: HostEndpoint,
    record: HostRecord,
    confirmed: bool,
    file_lease: Arc<PublicationLease>,
    // None retains uncertain remote identity only: a completed failed claim
    // has closed its SDK socket and owns no local tasks.
    runtime_owner: Option<centeral_sdk::OwnedTunnelPublication>,
}

// Capability ownership lives for this process; saved config contains no runtime secret.
static RUNTIME_PUBLICATIONS: LazyLock<Mutex<BTreeMap<PublicationKey, RuntimePublication>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn publication_key(record: &HostRecord) -> PublicationKey {
    (
        record.account_id.clone(),
        record.device_id.clone(),
        record.service_id.clone(),
    )
}

async fn retire_runtime_publication(publication: &RuntimePublication) -> Result<()> {
    let mut record = publication.record.clone();
    record.active = false;
    record.updated_at = unix_millis();
    let retirement = TunnelRetirement {
        resource_id: record_resource(&record),
        key: RECORD_KEY.into(),
        value: serde_json::to_vec(&record).map_err(config_error)?,
    };
    if let Some(owner) = &publication.runtime_owner {
        return owner
            .close(Some(retirement))
            .await
            .map_err(|error| match error {
                centeral_sdk::Error::Rejected { code, message }
                    if code == "publication_retirement_unconfirmed" =>
                {
                    Error::PublicationRetirementUnconfirmed(message)
                }
                error => centeral_error(error),
            });
    }
    let result = publication
        .client
        .remove_controlled_tcp_tunnel(
            &record.tunnel_id,
            &publication.endpoint.capability,
            Some(retirement),
        )
        .await;
    match result {
        // The Provider proved that this capability no longer owns the registration.
        // Its replacement and directory record must remain untouched.
        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "publication_replaced" => Ok(()),
        result => result.map_err(centeral_error),
    }
}

pub struct SshEngine {
    root: PathBuf,
    endpoint: Option<PathBuf>,
    provider_endpoint: Option<centeral_sdk::Endpoint>,
    config: Config,
    client: OnceCell<Arc<Client>>,
    controlled_host: Option<HostEndpoint>,
    raw_leases: Mutex<BTreeMap<PublicationKey, Arc<PublicationLease>>>,
    controlled_host_protocol: Option<String>,
}

impl SshEngine {
    pub fn default_config_dir() -> PathBuf {
        ProjectDirs::from("com", "SmallThingz", "CenteralSSH")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".centeralssh"))
    }

    pub fn open_default() -> Result<Self> {
        Self::open_inner(Self::default_config_dir(), None)
    }

    /// Bind queued built-in work to one already observed Provider generation.
    pub fn open_with_provider_endpoint(
        root: PathBuf,
        endpoint: centeral_sdk::Endpoint,
    ) -> Result<Self> {
        let mut engine = Self::open_inner(root, None)?;
        engine.provider_endpoint = Some(endpoint);
        Ok(engine)
    }

    /// Select a provider for this engine instance without changing its saved configuration.
    pub fn with_provider_endpoint(mut self, endpoint: PathBuf) -> Self {
        self.endpoint = Some(endpoint);
        self.provider_endpoint = None;
        self.client = OnceCell::new();
        self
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
            provider_endpoint: None,
            config,
            client: OnceCell::new(),
            controlled_host: None,
            raw_leases: Mutex::new(BTreeMap::new()),
            controlled_host_protocol: None,
        })
    }

    pub fn services(&self) -> &[ServiceConfig] {
        &self.config.services
    }

    /// The native capability belongs to this running host and is never serialized.
    pub fn set_controlled_host(&mut self, endpoint: HostEndpoint) {
        self.controlled_host = Some(endpoint);
        self.controlled_host_protocol = None;
    }

    /// Select an actual framed PTY host; this does not convert saved pipe services.
    pub fn set_terminal_host(&mut self, endpoint: HostEndpoint) {
        self.controlled_host = Some(endpoint);
        self.controlled_host_protocol = Some(centeral_sdk::terminal_stream::PROTOCOL.into());
    }

    fn validate_service_host_mode(&self, service: &ServiceConfig) -> Result<()> {
        if service
            .terminal_protocol
            .as_deref()
            .is_some_and(|protocol| protocol != centeral_sdk::terminal_stream::PROTOCOL)
        {
            return Err(Error::Config(
                "This shell uses an unsupported terminal protocol".into(),
            ));
        }
        if service.terminal_protocol != self.controlled_host_protocol
            || (service.terminal_protocol.is_some() && self.controlled_host.is_none())
        {
            return Err(Error::Config(
                "The saved shell mode does not match the running local host".into(),
            ));
        }
        Ok(())
    }

    /// Retire only this process's exact controlled registrations, retaining saved enabled intent.
    /// Native host shutdown remains a separate required step even when this reports an error.
    pub async fn stop_runtime_publications() -> Result<()> {
        let mut publications = RUNTIME_PUBLICATIONS.lock().await;
        let keys = publications.keys().cloned().collect::<Vec<_>>();
        let mut errors = Vec::new();
        for key in keys {
            let publication = publications.get(&key).expect("retained publication key");
            let result = retire_runtime_publication(publication).await;
            // Owned publication close always joins its local lease transport,
            // including when the remote inactive-record write fails.
            if result.is_ok()
                || publication
                    .runtime_owner
                    .as_ref()
                    .is_none_or(|owner| owner.is_closed())
            {
                publications.remove(&key);
            }
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::Centeral(errors.join("; ")))
        }
    }

    async fn lease_for_service(
        &self,
        service: &ServiceConfig,
    ) -> Result<Option<Arc<PublicationLease>>> {
        let Some(owner) = &service.owner else {
            return Ok(None);
        };
        let key = (
            owner.account_id.clone(),
            owner.device_id.clone(),
            service.id.clone(),
        );
        if let Some(publication) = RUNTIME_PUBLICATIONS.lock().await.get(&key) {
            if self
                .controlled_host
                .as_ref()
                .is_some_and(|endpoint| endpoint != &publication.endpoint)
            {
                return Err(publication_lease::busy());
            }
            return Ok(Some(Arc::clone(&publication.file_lease)));
        }
        if let Some(lease) = self.raw_leases.lock().await.get(&key).cloned() {
            return Ok(Some(lease));
        }
        acquire_file_lease(self.root.clone(), key).await.map(Some)
    }

    /// Start only the saved service the user reviewed. No other enabled service is adopted.
    pub async fn start_service_runtime(
        &mut self,
        expected: &ServiceConfig,
        expected_owner: &ServiceOwner,
    ) -> Result<PublicationReport> {
        self.validate_service_host_mode(expected)?;
        let endpoint = self.controlled_host.clone().ok_or(Error::InvalidEndpoint)?;
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let index = transaction
            .config
            .services
            .iter()
            .position(|service| service.id == expected.id)
            .ok_or_else(|| Error::UnknownService(expected.id.clone()))?;
        if transaction.config.services[index] != *expected
            || expected.owner.as_ref() != Some(expected_owner)
            || !expected.enabled
        {
            return Err(Error::Config(
                "The saved shell changed; review its current owner and settings before starting it"
                    .into(),
            ));
        }
        let client = self.client().await?;
        register(&client).await?;
        if owner_for_client(&client).await? != *expected_owner {
            return Err(Error::Config(
                "The Provider account or device changed; reopen the shell".into(),
            ));
        }
        let mut service = expected.clone();
        service.host = "127.0.0.1".into();
        service.port = endpoint.port;
        let groups = client.groups().await.map_err(centeral_error)?;
        // The atomic live claim must succeed before a competing publisher can
        // cause even the saved endpoint to be retargeted.
        let notice = self.publish_one(&client, &groups, &service, None).await?;
        transaction.config.services[index] = service;
        self.config = transaction.persist().await?.config;
        Ok(PublicationReport {
            skipped: Vec::new(),
            cleanup_notices: notice.into_iter().collect(),
        })
    }

    /// Stop this host's exact runtime publication without deleting saved intent.
    pub async fn stop_service_runtime(
        &self,
        id: &str,
        expected_owner: &ServiceOwner,
    ) -> Result<()> {
        let key = (
            expected_owner.account_id.clone(),
            expected_owner.device_id.clone(),
            id.into(),
        );
        let mut publications = RUNTIME_PUBLICATIONS.lock().await;
        let Some(publication) = publications.get(&key) else {
            return Ok(());
        };
        if self.controlled_host.as_ref() != Some(&publication.endpoint) {
            return Err(Error::Config(
                "This shell is hosted by another runtime".into(),
            ));
        }
        let result = retire_runtime_publication(publication).await;
        if result.is_ok()
            || publication
                .runtime_owner
                .as_ref()
                .is_none_or(|owner| owner.is_closed())
        {
            publications.remove(&key);
        }
        result
    }

    pub async fn current_owner(&self) -> Result<ServiceOwner> {
        let client = self.client().await?;
        register(&client).await?;
        owner_for_client(&client).await
    }

    /// Detect missing or stale process-owned registrations for the observed owner.
    /// This is only a refresh hint; publication revalidates ownership independently.
    pub async fn needs_runtime_restore(&self, current: &ServiceOwner) -> Result<bool> {
        let client = self.client().await?;
        let eligible: Vec<_> = self
            .config
            .services
            .iter()
            .filter(|service| service.enabled && service.owner.as_ref() == Some(current))
            .collect();
        if eligible.is_empty() {
            return Ok(false);
        }
        let local_restore = {
            let publications = RUNTIME_PUBLICATIONS.lock().await;
            eligible.iter().any(|service| {
                let key = (
                    current.account_id.clone(),
                    current.device_id.clone(),
                    service.id.clone(),
                );
                publications.get(&key).is_none_or(|publication| {
                    !publication.confirmed
                        || !client.shares_pinned_provider_generation(&publication.client)
                })
            })
        };
        if local_restore {
            return Ok(true);
        }
        // Another process may have replaced and retired a publication without a
        // Provider restart. Only a successful authoritative read establishes absence.
        let tunnels = client.tunnels().await.map_err(centeral_error)?;
        Ok(eligible
            .iter()
            .any(|service| !tunnels.iter().any(|tunnel| tunnel.id == service.id)))
    }

    /// Confirm only the reviewed local intent. Publication/cleanup is a separate operation.
    pub async fn confirm_service_owner(
        &mut self,
        expected: &ServiceConfig,
        owner: &ServiceOwner,
    ) -> Result<()> {
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let index = transaction
            .config
            .services
            .iter()
            .position(|service| service.id == expected.id)
            .ok_or_else(|| Error::UnknownService(expected.id.clone()))?;
        if transaction.config.services[index] != *expected || expected.owner.is_some() {
            return Err(Error::Config(
                "The saved shell changed; review its current account before confirming".into(),
            ));
        }
        if self.current_owner().await? != *owner {
            return Err(Error::Config(
                "The Provider account or device changed; review the confirmation again".into(),
            ));
        }
        if read_config(&self.root)? != transaction.config {
            return Err(Error::Config(
                "The saved shell changed during account confirmation".into(),
            ));
        }
        transaction.config.services[index].owner = Some(owner.clone());
        self.config = transaction.persist().await?.config;
        Ok(())
    }

    /// New UI/CLI intent records its explicitly captured account before publication.
    pub async fn add_or_update_service_owned(
        &mut self,
        id: &str,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        group_ids: Vec<String>,
        owner: ServiceOwner,
    ) -> Result<ServiceConfig> {
        self.validate_service_owner_and_groups(&owner, &group_ids)
            .await?;
        self.save_service(
            id,
            name,
            host,
            port,
            group_ids,
            ServiceWrite::Upsert(Some(owner)),
        )
        .await
    }

    /// Insert a locally absent service without replacing a concurrent writer's record.
    pub async fn insert_service_owned_if_absent(
        &mut self,
        id: &str,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        group_ids: Vec<String>,
        owner: ServiceOwner,
    ) -> Result<ServiceConfig> {
        self.validate_service_owner_and_groups(&owner, &group_ids)
            .await?;
        self.save_service(
            id,
            name,
            host,
            port,
            group_ids,
            ServiceWrite::InsertOwned(owner),
        )
        .await
    }

    async fn validate_service_owner_and_groups(
        &self,
        owner: &ServiceOwner,
        group_ids: &[String],
    ) -> Result<()> {
        if self.current_owner().await? != *owner {
            return Err(Error::Config(
                "The Provider account or device changed; reopen the shell form".into(),
            ));
        }
        if !group_ids.is_empty() {
            let groups = self
                .client()
                .await?
                .groups()
                .await
                .map_err(centeral_error)?;
            let unknown: BTreeSet<_> = group_ids
                .iter()
                .filter(|id| !groups.iter().any(|group| group.id == **id))
                .collect();
            if !unknown.is_empty() {
                return Err(Error::Config(format!(
                    "unknown Centeral group ID(s): {}. Choose existing IDs from Centeral's Groups page and retry",
                    unknown
                        .iter()
                        .map(|id| format!("{id:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        Ok(())
    }

    pub async fn retarget_services(&mut self, host: &str, port: u16) -> Result<()> {
        if host.trim().is_empty() || port == 0 {
            return Err(Error::InvalidEndpoint);
        }
        let current = self.current_owner().await?;
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let mut leases = Vec::new();
        for service in transaction
            .config
            .services
            .iter()
            .filter(|service| service.enabled && service.owner.as_ref() == Some(&current))
        {
            leases.push(self.lease_for_service(service).await?);
        }
        for service in transaction
            .config
            .services
            .iter_mut()
            .filter(|service| service.enabled && service.owner.as_ref() == Some(&current))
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
        self.save_service(id, name, host, port, group_ids, ServiceWrite::Upsert(None))
            .await
    }

    async fn save_service(
        &mut self,
        id: &str,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        group_ids: Vec<String>,
        write: ServiceWrite,
    ) -> Result<ServiceConfig> {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Config("invalid shell service identity".into()));
        }
        let host = host.into();
        if host.trim().is_empty() || port == 0 {
            return Err(Error::InvalidEndpoint);
        }
        let name = name.into();
        validate_service_name(&name)?;
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let previous = transaction
            .config
            .services
            .iter()
            .find(|service| service.id == id);
        let requested_owner = match write {
            ServiceWrite::Upsert(owner) => owner,
            ServiceWrite::InsertOwned(owner) => {
                if previous.is_some() {
                    return Err(Error::Config(
                        "shell service identity already exists".into(),
                    ));
                }
                Some(owner)
            }
        };
        let _lease = match previous {
            Some(previous) => self.lease_for_service(previous).await?,
            None => None,
        };
        let owner = match (previous, requested_owner) {
            (Some(previous), Some(owner)) => {
                if previous.owner.as_ref() != Some(&owner) {
                    return Err(Error::Config(
                        "Confirm the saved shell's account before changing its publication".into(),
                    ));
                }
                Some(owner)
            }
            (None, owner) => owner,
            (Some(previous), None) => previous.owner.clone(),
        };
        let service = ServiceConfig {
            terminal_protocol: previous
                .map(|service| service.terminal_protocol.clone())
                .unwrap_or_else(|| self.controlled_host_protocol.clone()),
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
            owner,
        };
        validate_service_name(&service.name)?;
        if service.name.trim().is_empty() {
            return Err(Error::Config("saved shell name cannot be blank".into()));
        }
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
        self.remove_service_checked(id, None).await
    }

    pub async fn remove_service_owned(
        &mut self,
        expected: &ServiceConfig,
        expected_owner: &ServiceOwner,
    ) -> Result<()> {
        self.remove_service_checked(&expected.id, Some((expected, expected_owner)))
            .await
    }

    async fn remove_service_checked(
        &mut self,
        id: &str,
        expected: Option<(&ServiceConfig, &ServiceOwner)>,
    ) -> Result<()> {
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        let service = transaction
            .config
            .services
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| Error::UnknownService(id.into()))?;
        if let Some((expected, expected_owner)) = expected
            && (service != *expected
                || service.owner.as_ref() != Some(expected_owner)
                || self.current_owner().await? != *expected_owner)
        {
            return Err(Error::Config(
                "The saved shell or Provider owner changed; review it again before removing it"
                    .into(),
            ));
        }
        let _lease = self.lease_for_service(&service).await?;
        if let Some((_, expected_owner)) = expected {
            let key = (
                expected_owner.account_id.clone(),
                expected_owner.device_id.clone(),
                service.id.clone(),
            );
            let owned = RUNTIME_PUBLICATIONS.lock().await.contains_key(&key);
            if !owned
                && self
                    .client()
                    .await?
                    .tunnels()
                    .await
                    .map_err(centeral_error)?
                    .iter()
                    .any(|tunnel| {
                        tunnel.id == service.id
                    && tunnel.endpoint_protocol
                        == centeral_sdk::protocol::TunnelEndpointProtocol::ControlledStreamV1
                    })
            {
                // A legacy host may not hold our file lease. Exact-row Remove
                // must not disable its saved intent or invalidate its directory.
                return Err(publication_lease::busy());
            }
        }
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
        let owner = owner_for_client(&client).await?;
        let mut service = service;
        service.owner = Some(resolve_service_owner(&client, &service, &owner).await?);
        let stored = transaction
            .config
            .services
            .iter_mut()
            .find(|entry| entry.id == id)
            .unwrap();
        stored.owner = service.owner.clone();
        transaction = transaction.persist().await?;
        self.config = transaction.config.clone();
        self.unpublish_one(&client, &service).await?;
        transaction
            .config
            .services
            .retain(|service| service.id != id);
        self.config = transaction.persist().await?.config;
        Ok(())
    }

    pub async fn publish_all(&mut self) -> Result<PublicationReport> {
        self.publish_services(false, None).await
    }

    /// Restore each missing or stale local publication without replacing a confirmed,
    /// present publication solely because a different service needs recovery.
    pub async fn restore_runtime_publications(&mut self) -> Result<PublicationReport> {
        self.publish_services(true, None).await
    }

    /// Reconnect only this host's existing publications for its original owner.
    /// A fresh client observes Provider restarts without adopting newly saved services.
    pub async fn restore_owned_runtime_publications(
        &self,
        expected: &ServiceOwner,
    ) -> Result<PublicationReport> {
        let endpoint = self
            .controlled_host
            .as_ref()
            .ok_or(Error::InvalidEndpoint)?;
        let owned: BTreeSet<String> = {
            let publications = RUNTIME_PUBLICATIONS.lock().await;
            publications
                .values()
                .filter(|publication| {
                    publication.record.account_id == expected.account_id
                        && publication.record.device_id == expected.device_id
                        && publication.endpoint == *endpoint
                })
                .map(|publication| publication.record.service_id.clone())
                .collect()
        };
        if owned.is_empty() {
            return Ok(PublicationReport::default());
        }
        let mut fresh = Self::open_inner(self.root.clone(), self.endpoint.clone())?;
        fresh.provider_endpoint = self.provider_endpoint.clone();
        fresh.set_controlled_host(endpoint.clone());
        fresh.controlled_host_protocol = self.controlled_host_protocol.clone();
        fresh.publish_services(true, Some((expected, &owned))).await
    }

    async fn publish_services(
        &mut self,
        restore_only: bool,
        scope: Option<(&ServiceOwner, &BTreeSet<String>)>,
    ) -> Result<PublicationReport> {
        let mut transaction = ConfigTransaction::begin(self.root.clone()).await?;
        self.config = transaction.config.clone();
        let client = self.client().await?;
        register(&client).await?;
        let current = owner_for_client(&client).await?;
        if let Some((expected, _)) = scope
            && current != *expected
        {
            return Err(Error::Config(
                "the Centeral account or device changed; waiting for the original shell owner"
                    .into(),
            ));
        }
        let mut report = PublicationReport::default();
        let mut eligible = BTreeSet::new();
        for service in &mut transaction.config.services {
            if scope.is_some_and(|(_, owned)| !owned.contains(&service.id)) {
                continue;
            }
            // A disabled intent is settled only by explicit Remove. Refresh must
            // neither adopt it nor let another account's retained history block work.
            if !service.enabled {
                continue;
            }
            if let Some(owner) = &service.owner {
                if owner != &current {
                    report.skipped.push(format!(
                        "Shell {} is saved for account {} on device {}; switch to that owner to publish it",
                        service.id, owner.account_id, owner.device_id,
                    ));
                    continue;
                }
            } else if let Some(owner) = resolve_legacy_owner(&client, service, &current).await? {
                service.owner = Some(owner);
            } else {
                report.skipped.push(format!(
                    "Confirm the account for saved shell {} before publishing it",
                    service.id,
                ));
                continue;
            }
            eligible.insert(service.id.clone());
        }
        // Claim cooperating runtime ownership before changing saved endpoints.
        // A busy shell is left untouched while independent saved shells can start.
        let mut file_leases = BTreeMap::new();
        for service in &transaction.config.services {
            if !eligible.contains(&service.id) {
                continue;
            }
            if let Err(error) = self.validate_service_host_mode(service) {
                eligible.remove(&service.id);
                report
                    .skipped
                    .push(format!("Shell {}: {error}", service.id));
                continue;
            }
            match self.lease_for_service(service).await {
                Ok(Some(lease)) => {
                    file_leases.insert(service.id.clone(), lease);
                }
                Ok(None) => {
                    return Err(Error::Config(
                        "The saved shell has no confirmed owner".into(),
                    ));
                }
                Err(error) if publication_lease::is_busy(&error) => {
                    eligible.remove(&service.id);
                    report
                        .skipped
                        .push(format!("Shell {}: {error}", service.id));
                }
                Err(error) => return Err(error),
            }
        }
        if restore_only {
            let (mut selected, restarted) = {
                let publications = RUNTIME_PUBLICATIONS.lock().await;
                let mut selected = BTreeSet::new();
                let mut restarted = BTreeMap::new();
                for id in &eligible {
                    let key = (
                        current.account_id.clone(),
                        current.device_id.clone(),
                        id.clone(),
                    );
                    match publications.get(&key) {
                        Some(publication)
                            if !client.shares_pinned_provider_generation(&publication.client) =>
                        {
                            restarted.insert(id.clone(), publication.endpoint.clone());
                        }
                        Some(publication)
                            if publication.confirmed
                                && self
                                    .controlled_host
                                    .as_ref()
                                    .is_none_or(|endpoint| publication.endpoint == *endpoint) => {}
                        _ => {
                            selected.insert(id.clone());
                        }
                    }
                }
                (selected, restarted)
            };
            // Current-generation local retries do not depend on listing. Otherwise,
            // reconcile restart/absence without replacing another live host's endpoint.
            if selected.is_empty() && !eligible.is_empty() {
                let tunnels = client.tunnels().await.map_err(centeral_error)?;
                for (id, endpoint) in restarted {
                    if tunnels
                        .iter()
                        .find(|tunnel| tunnel.id == id)
                        .is_none_or(|tunnel| {
                            tunnel.endpoint_protocol
                            == centeral_sdk::protocol::TunnelEndpointProtocol::ControlledStreamV1
                            && tunnel.host == "127.0.0.1"
                            && tunnel.port == endpoint.port
                        })
                    {
                        selected.insert(id);
                    }
                }
                if selected.is_empty() {
                    selected.extend(
                        eligible
                            .iter()
                            .filter(|id| !tunnels.iter().any(|tunnel| tunnel.id == **id))
                            .cloned(),
                    );
                }
            }
            eligible = selected;
        }
        if let Some(endpoint) = &self.controlled_host {
            if endpoint.port == 0 {
                return Err(Error::InvalidEndpoint);
            }
            for service in &mut transaction.config.services {
                if eligible.contains(&service.id) {
                    service.host = "127.0.0.1".into();
                    service.port = endpoint.port;
                }
            }
        }
        let groups = if eligible.is_empty() {
            Vec::new()
        } else {
            client.groups().await.map_err(centeral_error)?
        };
        for service in &transaction.config.services {
            if eligible.contains(&service.id)
                && let Some(notice) = self
                    .publish_one(
                        &client,
                        &groups,
                        service,
                        file_leases.get(&service.id).cloned(),
                    )
                    .await?
            {
                report.cleanup_notices.push(notice);
            }
        }
        // Claims have succeeded; failed competing registration never persists a retarget.
        self.config = transaction.persist().await?.config;
        Ok(report)
    }

    async fn unpublish_one(&self, client: &Client, service: &ServiceConfig) -> Result<()> {
        let current = owner_for_client(client).await?;
        resolve_service_owner(client, service, &current).await?;
        let mut record = self.local_record(client, service, false).await?;
        let key = publication_key(&record);
        let mut publications = RUNTIME_PUBLICATIONS.lock().await;
        if let Some(publication) = publications.get(&key) {
            let result = retire_runtime_publication(publication).await;
            if result.is_ok()
                || publication
                    .runtime_owner
                    .as_ref()
                    .is_none_or(|owner| owner.is_closed())
            {
                publications.remove(&key);
            }
            return result;
        }
        drop(publications);
        if record.name.trim().is_empty() || validate_service_name(&record.name).is_err() {
            // Legacy invalid names must not prevent publishing an inactive cleanup record.
            record.name = "Shell".into();
        }
        let tunnels = client.tunnels().await.map_err(centeral_error)?;
        if tunnels.iter().any(|tunnel| {
            tunnel.id == service.id
                && tunnel.endpoint_protocol
                    == centeral_sdk::protocol::TunnelEndpointProtocol::ControlledStreamV1
        }) {
            // No retained endpoint means this engine cannot prove ownership of
            // the controlled runtime. Do not invalidate another host's record.
            return Err(publication_lease::busy());
        }
        publish_record(client, &record).await?;
        if tunnels.iter().any(|tunnel| tunnel.id == service.id) {
            client
                .remove_tunnel(&service.id)
                .await
                .map_err(centeral_error)?;
        }
        self.raw_leases.lock().await.remove(&key);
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
            let bytes = match client.kv_get(&resource.key.resource_id, RECORD_KEY).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(error) if unavailable_discovery_resource(&error) => continue,
                Err(error) => return Err(centeral_error(error)),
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

    pub async fn connect(&self, host: &HostRecord) -> Result<OwnedLocalForward> {
        self.connect_with_local_echo(host, false).await
    }

    pub async fn connect_with_local_echo(
        &self,
        host: &HostRecord,
        local_echo: bool,
    ) -> Result<OwnedLocalForward> {
        if host.terminal_protocol.is_some() {
            return Err(Error::Config(
                "This shell requires an embedded terminal with PTY support".into(),
            ));
        }
        self.connect_stream(host, local_echo).await
    }

    /// The caller must negotiate the framed terminal stream before accepting input.
    pub async fn connect_terminal(&self, host: &HostRecord) -> Result<OwnedLocalForward> {
        if host.terminal_protocol.as_deref() != Some(centeral_sdk::terminal_stream::PROTOCOL) {
            return Err(Error::Config(
                "This host does not advertise a supported PTY terminal".into(),
            ));
        }
        self.connect_stream(host, false).await
    }

    async fn connect_stream(
        &self,
        host: &HostRecord,
        local_echo: bool,
    ) -> Result<OwnedLocalForward> {
        let client = self.client().await?;
        register(&client).await?;
        let (local_account_id, _) = client.identity().await.map_err(centeral_error)?;
        client
            .open_controlled_local_tcp_forward_with_local_echo(
                host.target(&local_account_id),
                &host.tunnel_id,
                local_echo,
            )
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
        client: &Arc<Client>,
        groups: &[GroupRecord],
        service: &ServiceConfig,
        preclaimed: Option<Arc<PublicationLease>>,
    ) -> Result<Option<String>> {
        self.validate_service_host_mode(service)?;
        let record = self.local_record(client, service, service.enabled).await?;
        // Serialize process-owned publication and retirement. Register ownership before
        // the first IPC await so cancellation cannot lose an uncertain registration.
        let mut publications = RUNTIME_PUBLICATIONS.lock().await;
        let key = publication_key(&record);
        let mut cleanup_notice = None;
        let file_lease = if let Some(previous) = publications.get(&key) {
            if self.controlled_host.as_ref() != Some(&previous.endpoint) {
                return Err(publication_lease::busy());
            }
            Arc::clone(&previous.file_lease)
        } else if let Some(lease) = preclaimed {
            lease
        } else if let Some(lease) = self.raw_leases.lock().await.get(&key).cloned() {
            lease
        } else {
            acquire_file_lease(self.root.clone(), key.clone()).await?
        };
        if let Some(endpoint) = &self.controlled_host {
            let reuse = publications.get(&key).is_some_and(|previous| {
                previous.endpoint == *endpoint
                    && client.shares_pinned_provider_generation(&previous.client)
                    && previous
                        .runtime_owner
                        .as_ref()
                        .is_some_and(|owner| !owner.is_closed())
            });
            if !reuse && let Some(previous) = publications.get(&key) {
                let generation_changed =
                    !client.shares_pinned_provider_generation(&previous.client);
                let result = retire_runtime_publication(previous).await;
                let local_closed = previous
                    .runtime_owner
                    .as_ref()
                    .is_none_or(|owner| owner.is_closed());
                if result.is_ok() || local_closed {
                    publications.remove(&key);
                }
                if let Err(error) = result {
                    let exact_unconfirmed =
                        matches!(&error, Error::PublicationRetirementUnconfirmed(_));
                    if local_closed && (generation_changed || exact_unconfirmed) {
                        cleanup_notice = Some(format!(
                            "Previous shell cleanup could not confirm removal: {error}. Its local publication socket is closed."
                        ));
                    } else {
                        return Err(error);
                    }
                }
            }
            if reuse {
                client
                    .register_controlled_tcp_tunnel(
                        &service.id,
                        &service.name,
                        "127.0.0.1",
                        endpoint.clone(),
                    )
                    .await
                    .map_err(centeral_error)?;
                let publication = publications.get_mut(&key).expect("retained publication");
                publication.record = record.clone();
                publication.confirmed = false;
            } else {
                publications.insert(
                    key.clone(),
                    RuntimePublication {
                        client: Arc::clone(client),
                        endpoint: endpoint.clone(),
                        record: record.clone(),
                        confirmed: false,
                        file_lease,
                        runtime_owner: None,
                    },
                );
                let claim = client
                    .claim_controlled_tcp_tunnel(
                        &service.id,
                        &service.name,
                        "127.0.0.1",
                        endpoint.clone(),
                    )
                    .await;
                match claim {
                    Ok(owner) => {
                        publications
                            .get_mut(&key)
                            .expect("retained publication")
                            .runtime_owner = Some(owner);
                    }
                    Err(error) => {
                        if matches!(&error, centeral_sdk::Error::Rejected { code, .. } if code == "publication_owned")
                        {
                            // This is a definitive pre-admission refusal. Our
                            // host never owned the existing publication.
                            publications.remove(&key);
                        }
                        return Err(centeral_error(error));
                    }
                }
            }
        } else {
            if publications.contains_key(&key) {
                return Err(Error::Config(
                    "Stop the current managed shell before changing its runtime endpoint".into(),
                ));
            }
            // Raw compatibility callers retain the same cross-process ownership
            // for as long as this engine remains alive.
            self.raw_leases.lock().await.insert(key, file_lease);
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
        }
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
        let result = publish_record(client, &record).await;
        if result.is_ok()
            && self.controlled_host.is_some()
            && let Some(publication) = publications.get_mut(&publication_key(&record))
        {
            publication.confirmed = true;
        }
        drop(publications);
        result.map(|()| cleanup_notice)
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
            terminal_protocol: service.terminal_protocol.clone(),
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

    async fn client(&self) -> Result<Arc<Client>> {
        self.client
            .get_or_try_init(|| async {
                let client = match &self.provider_endpoint {
                    Some(endpoint) => Client::connect_to_endpoint(APP_ID, endpoint.clone()).await,
                    None => match &self.endpoint {
                        Some(path) => Client::connect_to(APP_ID, path).await,
                        None => Client::connect(APP_ID).await,
                    },
                }
                .map_err(|_| Error::CenteralUnavailable)?;
                Ok(Arc::new(
                    client
                        .pin_provider_generation()
                        .await
                        .map_err(centeral_error)?,
                ))
            })
            .await
            .cloned()
    }
}

async fn owner_for_client(client: &Client) -> Result<ServiceOwner> {
    let (account_id, _) = client.identity().await.map_err(centeral_error)?;
    let device = client
        .devices()
        .await
        .map_err(centeral_error)?
        .into_iter()
        .find(|device| device.current)
        .ok_or_else(|| Error::Config("Centeral has no current device".into()))?;
    Ok(ServiceOwner {
        account_id,
        device_id: device.id,
    })
}

async fn resolve_service_owner(
    client: &Client,
    service: &ServiceConfig,
    current: &ServiceOwner,
) -> Result<ServiceOwner> {
    if let Some(owner) = &service.owner {
        if owner != current {
            return Err(Error::Config(format!(
                "Shell {} belongs to account {} on device {}; switch to that owner before publishing or remote cleanup",
                service.id, owner.account_id, owner.device_id
            )));
        }
        return Ok(owner.clone());
    }
    resolve_legacy_owner(client, service, current)
        .await?
        .ok_or_else(|| {
            Error::Config(format!(
                "Confirm the account for saved shell {} before publication or remote cleanup",
                service.id,
            ))
        })
}

async fn resolve_legacy_owner(
    client: &Client,
    service: &ServiceConfig,
    current: &ServiceOwner,
) -> Result<Option<ServiceOwner>> {
    let resource_id = format!("hosts/{}/{}", current.device_id, service.id);
    let present = client
        .list_resources()
        .await
        .map_err(centeral_error)?
        .into_iter()
        .any(|resource| {
            resource.key.app_id == APP_ID
                && resource.key.resource_id == resource_id
                && resource.kind == ResourceKind::KeyValue
        });
    if present
        && let Some(bytes) = client
            .kv_get(&resource_id, RECORD_KEY)
            .await
            .map_err(centeral_error)?
        && let Ok(record) = serde_json::from_slice::<HostRecord>(&bytes)
        && record.account_id == current.account_id
        && record.device_id == current.device_id
        && record.service_id == service.id
        && record.tunnel_id == service.id
        && client
            .tunnels()
            .await
            .map_err(centeral_error)?
            .iter()
            .any(|tunnel| tunnel.id == service.id)
    {
        return Ok(Some(current.clone()));
    }
    Ok(None)
}

async fn register(client: &Client) -> Result<()> {
    client
        .register_app(APP_DISPLAY_NAME, Vec::new())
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

// These exact Provider resource-resolution responses describe a row that is no
// longer readable after a normal sharing/registration change. Codes alone also
// cover unrelated failures, which must remain visible rather than becoming an
// empty successful discovery result.
const UNREGISTERED_DISCOVERY_RESOURCE: &str = "application resource is not registered or shared";
const UNSHARED_DISCOVERY_RESOURCE: &str =
    "resource is not owned by or currently shared with this account";

fn unavailable_discovery_resource(error: &centeral_sdk::Error) -> bool {
    matches!(
        error,
        centeral_sdk::Error::Rejected { code, message }
            if matches!(
                (code.as_str(), message.as_str()),
                ("not_found", UNREGISTERED_DISCOVERY_RESOURCE)
                    | ("permission_denied", UNSHARED_DISCOVERY_RESOURCE)
            )
    )
}

fn centeral_error(error: centeral_sdk::Error) -> Error {
    Error::Centeral(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compiled_variant_sends_its_exact_app_identity_to_the_provider() {
        use centeral_sdk::protocol::{Request, Response};

        struct RecordingProvider {
            service: centeral::service::CenteralService,
            app_ids: Arc<std::sync::Mutex<Vec<String>>>,
        }
        impl centeral_sdk::Handler for RecordingProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                self.app_ids.lock().unwrap().push(app_id.to_owned());
                centeral_sdk::Handler::handle(&self.service, app_id, request).await
            }
        }

        let (expected_id, expected_name) = if cfg!(feature = "qa-app-id") {
            ("com.smallthingz.centeralssh.qa", "CenteralSSH QA")
        } else {
            ("com.smallthingz.centeralssh", "CenteralSSH")
        };
        assert_eq!(APP_ID, expected_id);
        assert_eq!(APP_DISPLAY_NAME, expected_name);
        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("provider.json");
        let app_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = centeral_sdk::Server::bind(
            &endpoint,
            RecordingProvider {
                service: centeral::service::CenteralService::open(provider.path().join("data"))
                    .unwrap(),
                app_ids: app_ids.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut server_task = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let engine = SshEngine::open_with_endpoint(config.path().into(), endpoint).unwrap();
        let budget = std::time::Duration::from_secs(5);
        let result = tokio::time::timeout(budget, engine.current_owner()).await;
        // Even a request timeout must release this test's exact server.
        let _ = stop.send(());
        let shutdown = tokio::time::timeout(budget, &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = tokio::time::timeout(budget, server_task).await;
            panic!("variant identity fixture server did not stop");
        }
        shutdown.unwrap().unwrap().unwrap();
        result.expect("variant identity request timed out").unwrap();
        let observed = app_ids.lock().unwrap();
        assert!(
            observed.len() >= 3,
            "registration, identity and devices must reach the Provider"
        );
        assert!(observed.iter().all(|id| id == expected_id));
    }

    #[test]
    fn discovery_unavailability_matches_only_exact_resource_responses() {
        for (code, message) in [
            (
                "not_found",
                "application resource is not registered or shared",
            ),
            (
                "permission_denied",
                "resource is not owned by or currently shared with this account",
            ),
        ] {
            assert!(unavailable_discovery_resource(
                &centeral_sdk::Error::Rejected {
                    code: code.into(),
                    message: message.into(),
                }
            ));
            for (code, message) in [
                (code.to_owned(), format!("{message} (different failure)")),
                ("different_code".into(), message.to_owned()),
            ] {
                assert!(!unavailable_discovery_resource(
                    &centeral_sdk::Error::Rejected { code, message }
                ));
            }
        }
        for error in [
            centeral_sdk::Error::NotRunning,
            centeral_sdk::Error::Protocol("invalid response".into()),
            centeral_sdk::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ] {
            assert!(!unavailable_discovery_resource(&error));
        }
    }

    #[tokio::test]
    async fn discovery_skips_only_unavailable_rows_and_preserves_other_failures() {
        use centeral_sdk::protocol::{Request, ResourceKey, ResourceRecord, Response};

        #[derive(Default)]
        struct Replies {
            resources: Vec<ResourceRecord>,
            values: BTreeMap<String, Response>,
            failed_request: Option<(Request, Response)>,
        }
        struct DiscoveryProvider {
            service: centeral::service::CenteralService,
            replies: Arc<std::sync::Mutex<Replies>>,
            requests: Arc<std::sync::Mutex<Vec<Request>>>,
        }
        impl centeral_sdk::Handler for DiscoveryProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                self.requests.lock().unwrap().push(request.clone());
                let scripted = {
                    let replies = self.replies.lock().unwrap();
                    if let Some((failed, response)) = &replies.failed_request
                        && *failed == request
                    {
                        Some(response.clone())
                    } else {
                        match &request {
                            Request::ListResources => {
                                Some(Response::Resources(replies.resources.clone()))
                            }
                            Request::KvGet { resource_id, .. } => Some(
                                replies
                                    .values
                                    .get(resource_id)
                                    .cloned()
                                    .unwrap_or(Response::Value(None)),
                            ),
                            _ => None,
                        }
                    }
                };
                match scripted {
                    Some(response) => response,
                    None => centeral_sdk::Handler::handle(&self.service, app_id, request).await,
                }
            }
        }
        fn resource(id: &str) -> ResourceRecord {
            ResourceRecord {
                key: ResourceKey {
                    app_id: APP_ID.into(),
                    resource_id: id.into(),
                },
                display_name: id.into(),
                kind: ResourceKind::KeyValue,
                public_key: "11".repeat(32),
                metadata: BTreeMap::new(),
            }
        }
        fn rejected(code: &str, message: &str) -> Response {
            Response::Error {
                code: code.into(),
                message: message.into(),
            }
        }
        fn assert_no_resource_mutations(requests: &std::sync::Mutex<Vec<Request>>) {
            assert!(requests.lock().unwrap().iter().all(|request| matches!(
                request,
                Request::RegisterApp(_)
                    | Request::GetIdentity
                    | Request::ListDevices
                    | Request::ListResources
                    | Request::KvGet { .. }
            )));
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("provider.json");
        let replies = Arc::new(std::sync::Mutex::new(Replies::default()));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = centeral_sdk::Server::bind(
            &endpoint,
            DiscoveryProvider {
                service: centeral::service::CenteralService::open(provider.path().join("data"))
                    .unwrap(),
                replies: replies.clone(),
                requests: requests.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut servers = tokio::task::JoinSet::new();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let exercise = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let engine = SshEngine::open_with_endpoint(config.path().into(), endpoint).unwrap();
            let owner = engine.current_owner().await.unwrap();
            let host = HostRecord {
                terminal_protocol: None,
                service_id: "valid-service".into(),
                name: "Still available".into(),
                account_id: owner.account_id,
                device_id: "different-device".into(),
                device_name: "Fixture remote device".into(),
                tunnel_id: "valid-service".into(),
                active: true,
                updated_at: 0,
                group_ids: vec![],
            };
            assert_ne!(host.device_id, owner.device_id);
            let valid = Response::Value(Some(serde_json::to_vec(&host).unwrap()));
            let unavailable = [
                (
                    "not_found",
                    "application resource is not registered or shared",
                ),
                (
                    "permission_denied",
                    "resource is not owned by or currently shared with this account",
                ),
            ];
            for (code, message) in unavailable {
                for order in [["unavailable", "valid"], ["valid", "unavailable"]] {
                    *replies.lock().unwrap() = Replies {
                        resources: order.into_iter().map(resource).collect(),
                        values: BTreeMap::from([
                            ("unavailable".into(), rejected(code, message)),
                            ("valid".into(), valid.clone()),
                        ]),
                        failed_request: None,
                    };
                    requests.lock().unwrap().clear();
                    assert_eq!(engine.discover().await.unwrap(), vec![host.clone()]);
                    assert_no_resource_mutations(&requests);
                }
                replies.lock().unwrap().resources = vec![resource("unavailable")];
                requests.lock().unwrap().clear();
                assert!(engine.discover().await.unwrap().is_empty());
                assert_no_resource_mutations(&requests);
            }

            for (code, message) in [
                ("permission_denied", "application admission failed"),
                ("not_found", "account was not found"),
                (
                    "different_code",
                    "application resource is not registered or shared",
                ),
                ("storage", "fixture storage read failed"),
                ("transport", "fixture peer connection failed"),
                ("provider_changed", "fixture account changed"),
            ] {
                *replies.lock().unwrap() = Replies {
                    resources: ["unavailable", "valid", "failed"]
                        .into_iter()
                        .map(resource)
                        .collect(),
                    values: BTreeMap::from([
                        (
                            "unavailable".into(),
                            rejected(unavailable[0].0, unavailable[0].1),
                        ),
                        ("valid".into(), valid.clone()),
                        ("failed".into(), rejected(code, message)),
                    ]),
                    failed_request: None,
                };
                requests.lock().unwrap().clear();
                let error = engine.discover().await.unwrap_err();
                assert!(matches!(error, Error::Centeral(details) if
                    details.contains(code) && details.contains(message)));
                assert_no_resource_mutations(&requests);
            }

            for request in [
                Request::GetIdentity,
                Request::ListDevices,
                Request::ListResources,
            ] {
                for (code, message) in unavailable {
                    *replies.lock().unwrap() = Replies {
                        failed_request: Some((request.clone(), rejected(code, message))),
                        ..Replies::default()
                    };
                    requests.lock().unwrap().clear();
                    let error = engine.discover().await.unwrap_err();
                    assert!(matches!(error, Error::Centeral(details) if
                        details.contains(code) && details.contains(message)));
                    assert_no_resource_mutations(&requests);
                }
            }
            assert!(!config.path().join("config.json").exists());
        })
        .await;
        let _ = stop.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), servers.join_next())
            .await
            .expect("discovery fixture did not stop")
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(servers.is_empty());
        exercise.expect("discovery fixture timed out");
    }

    #[tokio::test]
    async fn explicit_group_validation_preserves_saved_and_published_state() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct GroupProvider {
            service: centeral::service::CenteralService,
            requests: Arc<std::sync::Mutex<Vec<Request>>>,
            reject_groups: Arc<AtomicBool>,
        }
        impl centeral_sdk::Handler for GroupProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                self.requests.lock().unwrap().push(request.clone());
                if matches!(&request, Request::ListGroups)
                    && self.reject_groups.load(Ordering::SeqCst)
                {
                    return Response::Error {
                        code: "temporarily_unavailable".into(),
                        message: "owned fixture group listing is unavailable".into(),
                    };
                }
                centeral_sdk::Handler::handle(&self.service, app_id, request).await
            }
        }
        fn assert_validation_requests(
            requests: &std::sync::Mutex<Vec<Request>>,
            expected_group_lists: usize,
        ) {
            let requests = requests.lock().unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| matches!(request, Request::ListGroups))
                    .count(),
                expected_group_lists
            );
            assert!(requests.iter().all(|request| matches!(
                request,
                Request::RegisterApp(_)
                    | Request::GetIdentity
                    | Request::ListDevices
                    | Request::ListGroups
            )));
        }
        async fn publication_snapshot(client: &Client) -> serde_json::Value {
            let resources = client.list_resources().await.unwrap();
            let mut records = Vec::new();
            for resource in &resources {
                records.push((
                    resource.key.resource_id.clone(),
                    client
                        .kv_get(&resource.key.resource_id, RECORD_KEY)
                        .await
                        .unwrap(),
                ));
            }
            serde_json::json!({
                "tunnels": client.tunnels().await.unwrap(),
                "groups": client.groups().await.unwrap(),
                "resources": resources,
                "records": records,
            })
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("provider.json");
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reject_groups = Arc::new(AtomicBool::new(false));
        let server = centeral_sdk::Server::bind(
            &endpoint,
            GroupProvider {
                service: centeral::service::CenteralService::open(provider.path().join("data"))
                    .unwrap(),
                requests: requests.clone(),
                reject_groups: reject_groups.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut servers = tokio::task::JoinSet::new();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let exercise = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let mut engine =
                SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
            let owner = engine.current_owner().await.unwrap();
            let client = engine.client().await.unwrap();
            let first = client.create_group("Owned first group").await.unwrap();
            let second = client.create_group("Owned second group").await.unwrap();
            let missing = "missing-owned-group".to_owned();
            let id = SshEngine::new_service_id();
            let config_path = config.path().join("config.json");

            requests.lock().unwrap().clear();
            let error = engine
                .add_or_update_service_owned(
                    &id,
                    "Invalid new shell",
                    "127.0.0.1",
                    2222,
                    vec![missing.clone()],
                    owner.clone(),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Config(message) if
                message.contains(&missing) && message.contains("Groups page")));
            assert!(engine.services().is_empty());
            assert!(!config_path.exists());
            assert_validation_requests(&requests, 1);

            // The local retry API can retain unrelated legacy intent without a lookup.
            let legacy = engine
                .add_service("Legacy intent", "127.0.0.1", 2223, vec![missing.clone()])
                .await
                .unwrap();
            let selected = vec![second.id.clone(), first.id.clone(), second.id.clone()];
            requests.lock().unwrap().clear();
            let saved = engine
                .add_or_update_service_owned(
                    &id,
                    "Valid shell",
                    "127.0.0.1",
                    2222,
                    selected.clone(),
                    owner.clone(),
                )
                .await
                .unwrap();
            assert_eq!(saved.group_ids, selected);
            assert_validation_requests(&requests, 1);
            assert_eq!(engine.services()[0], legacy);
            assert_eq!(engine.publish_all().await.unwrap().skipped.len(), 1);
            assert_eq!(client.tunnels().await.unwrap().len(), 1);
            let saved_bytes = std::fs::read(&config_path).unwrap();
            let saved_services = engine.services().to_vec();
            let published = publication_snapshot(&client).await;

            for candidate in [SshEngine::new_service_id(), id.clone()] {
                for selected in [
                    vec![missing.clone()],
                    vec![first.id.clone(), missing.clone(), missing.clone()],
                ] {
                    requests.lock().unwrap().clear();
                    let error = engine
                        .add_or_update_service_owned(
                            &candidate,
                            "Rejected change",
                            "127.0.0.1",
                            3333,
                            selected,
                            owner.clone(),
                        )
                        .await
                        .unwrap_err();
                    assert!(matches!(error, Error::Config(message) if
                        message.contains(&missing)
                            && message.contains("Groups page")
                            && !message.contains(&first.id)));
                    assert_validation_requests(&requests, 1);
                    assert_eq!(engine.services(), saved_services.as_slice());
                    assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);
                    assert_eq!(
                        SshEngine::open(config.path().into()).unwrap().services(),
                        saved_services.as_slice()
                    );
                    assert_eq!(publication_snapshot(&client).await, published);
                }
            }

            reject_groups.store(true, Ordering::SeqCst);
            requests.lock().unwrap().clear();
            let error = engine
                .add_or_update_service_owned(
                    &id,
                    "Listing failed",
                    "127.0.0.1",
                    4444,
                    vec![first.id.clone()],
                    owner.clone(),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Centeral(message) if
                message.contains("temporarily_unavailable")
                    && message.contains("owned fixture group listing is unavailable")
                    && !message.contains("unknown")));
            assert_validation_requests(&requests, 1);
            assert_eq!(engine.services(), saved_services.as_slice());
            assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);

            // This writer opened before a different same-owner writer inserted a record.
            let mut stale = SshEngine::open_with_endpoint(config.path().into(), endpoint).unwrap();
            // An unshared request must still work when listing groups is unavailable.
            requests.lock().unwrap().clear();
            let unshared = engine
                .add_or_update_service_owned(
                    &SshEngine::new_service_id(),
                    "Own devices only",
                    "127.0.0.1",
                    2224,
                    vec![],
                    owner.clone(),
                )
                .await
                .unwrap();
            assert!(unshared.group_ids.is_empty());
            assert_validation_requests(&requests, 0);
            assert_eq!(
                SshEngine::open(config.path().into()).unwrap().services(),
                engine.services()
            );
            reject_groups.store(false, Ordering::SeqCst);

            // Insert-if-absent checks the locked on-disk state, not the stale cache.
            let concurrent_bytes = std::fs::read(&config_path).unwrap();
            let concurrent_records = engine.services().to_vec();
            let stale_records = stale.services().to_vec();
            requests.lock().unwrap().clear();
            let error = stale
                .insert_service_owned_if_absent(
                    &unshared.id,
                    "Must not overwrite",
                    "127.0.0.1",
                    3333,
                    vec![first.id.clone()],
                    owner.clone(),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Config(message) if
                message == "shell service identity already exists"));
            assert_validation_requests(&requests, 1);
            assert_eq!(std::fs::read(&config_path).unwrap(), concurrent_bytes);
            assert_eq!(stale.services(), stale_records.as_slice());
            assert_eq!(
                SshEngine::open(config.path().into()).unwrap().services(),
                concurrent_records.as_slice()
            );

            requests.lock().unwrap().clear();
            let inserted = stale
                .insert_service_owned_if_absent(
                    &SshEngine::new_service_id(),
                    "New absent shell",
                    "127.0.0.1",
                    2225,
                    vec![first.id.clone()],
                    owner,
                )
                .await
                .unwrap();
            assert_validation_requests(&requests, 1);
            let mut expected = concurrent_records;
            expected.push(inserted);
            assert_eq!(stale.services(), expected.as_slice());
            assert_eq!(
                SshEngine::open(config.path().into()).unwrap().services(),
                expected.as_slice()
            );
            assert_eq!(publication_snapshot(&client).await, published);
        })
        .await;
        let _ = stop.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), servers.join_next())
            .await
            .expect("group validation fixture did not stop")
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(servers.is_empty());
        exercise.expect("group validation fixture timed out");
    }

    #[test]
    fn blank_names_get_a_readable_fallback() {
        assert!(fallback_name("  ").starts_with("Shell "));
    }

    #[test]
    fn own_hosts_route_to_the_exact_device() {
        let host = HostRecord {
            terminal_protocol: None,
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
        assert_eq!(host.target("cc"), Target::account_device("aa", "bb"));
    }

    #[test]
    fn optional_service_names_follow_the_provider_utf8_byte_limit() {
        assert!(validate_service_name("").is_ok());
        assert!(validate_service_name(&" ".repeat(257)).is_ok());
        assert!(validate_service_name(&"x".repeat(256)).is_ok());
        assert!(validate_service_name(&"x".repeat(257)).is_err());
        assert!(validate_service_name(&"é".repeat(128)).is_ok());
        assert!(validate_service_name(&"é".repeat(129)).is_err());
        assert!(validate_service_name(&format!(" \t{}\n", "é".repeat(128))).is_ok());
    }

    #[tokio::test]
    async fn names_at_the_provider_byte_limit_are_saved_trimmed() {
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        for name in ["x".repeat(256), "é".repeat(128)] {
            let service = engine
                .add_service(format!(" \t{name}\n"), "127.0.0.1", 22, vec![])
                .await
                .unwrap();
            assert_eq!(service.name, name);
        }
        assert_eq!(
            SshEngine::open(root.path().into()).unwrap().services(),
            engine.services()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_configuration_is_created_without_group_or_other_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        let saved = engine
            .add_service("Private shell", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        let mode = std::fs::metadata(root.path().join("config.json"))
            .unwrap()
            .permissions()
            .mode();
        // Do not change the process-wide umask in a parallel test suite.
        assert_eq!(mode & 0o7177, 0);
        assert_eq!(
            SshEngine::open(root.path().into()).unwrap().services(),
            &[saved]
        );
    }

    #[tokio::test]
    async fn an_invalid_new_name_does_not_create_saved_configuration() {
        let root = tempfile::tempdir().unwrap();
        let mut engine = SshEngine::open(root.path().into()).unwrap();
        assert!(
            engine
                .add_service("é".repeat(129), "127.0.0.1", 22, vec![])
                .await
                .is_err()
        );
        assert!(engine.services().is_empty());
        assert!(!root.path().join("config.json").exists());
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

    #[test]
    fn canceled_config_lock_wait_releases_blocking_capacity_and_cannot_commit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        runtime.block_on(async {
            let mut engine = SshEngine::open(root.path().into()).unwrap();
            let service = engine
                .add_service("Original", "127.0.0.1", 1001, vec![])
                .await
                .unwrap();
            let config_path = root.path().join("config.json");
            let before = std::fs::read(&config_path).unwrap();
            let held = ConfigTransaction::begin(root.path().into()).await.unwrap();
            let mut queued = SshEngine::open(root.path().into()).unwrap();
            let queued_id = service.id.clone();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let waiter = tokio::spawn(async move {
                started_tx.send(()).unwrap();
                queued
                    .add_or_update_service(&queued_id, "Canceled", "127.0.0.1", 1002, vec![])
                    .await
            });
            // On this current-thread runtime, the waiter reaches its first
            // pending await before this receiver resumes and cancels it.
            started_rx.await.unwrap();
            waiter.abort();
            let canceled = waiter.await;
            let mut probe = tokio::task::spawn_blocking(|| ());
            let capacity =
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut probe).await;
            // Release contention before asserting, including on the old broken
            // implementation, so an assertion failure cannot hang runtime Drop.
            drop(held);
            if capacity.is_err() {
                tokio::time::timeout(std::time::Duration::from_secs(2), probe)
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert!(canceled.unwrap_err().is_cancelled());
            assert_eq!(std::fs::read(&config_path).unwrap(), before);
            engine
                .add_or_update_service(&service.id, "Fresh", "127.0.0.1", 1003, vec![])
                .await
                .unwrap();
            let reopened = SshEngine::open(root.path().into()).unwrap();
            assert_eq!(reopened.services().len(), 1);
            assert_eq!(reopened.services()[0].name, "Fresh");
            assert_eq!(reopened.services()[0].port, 1003);
            assert!(
                matches!(capacity, Ok(Ok(()))),
                "canceling a lock wait must release blocking capacity before the lock is available"
            );
        });
    }

    #[tokio::test]
    async fn instance_endpoint_override_routes_requests_without_persisting_the_selection() {
        let root = tempfile::tempdir().unwrap();
        let provider = tempfile::tempdir().unwrap();
        let missing = provider.path().join("missing.json");
        let engine = SshEngine::open_with_endpoint(root.path().into(), missing).unwrap();
        assert!(engine.groups().await.is_err());
        let endpoint = provider.path().join("explicit endpoint.json");
        let service =
            centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .unwrap();
        let server_task = tokio::spawn(server.run());
        let engine = engine.with_provider_endpoint(endpoint);
        let result = engine.groups().await;
        server_task.abort();
        assert!(server_task.await.unwrap_err().is_cancelled());
        assert!(result.unwrap().is_empty());
        assert!(
            SshEngine::open(root.path().into())
                .unwrap()
                .endpoint
                .is_none()
        );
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
        let services_before = engine.services().to_vec();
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
        assert!(
            engine
                .add_or_update_service(&id, "x".repeat(257), "127.0.0.1", 22, vec![])
                .await
                .is_err()
        );
        assert_eq!(engine.services(), services_before.as_slice());
        assert_eq!(
            std::fs::read(root.path().join("config.json")).unwrap(),
            before
        );
        engine
            .add_or_update_service(&id, "Recovered", "127.0.0.1", 22, vec![])
            .await
            .unwrap();
        confirm_owned_fixture(&mut engine, &id).await;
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
        let exercise = tokio::spawn(async move {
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
            confirm_owned_fixture(&mut setup, &removed.id).await;
            confirm_owned_fixture(&mut setup, &kept.id).await;
            setup.publish_all().await.unwrap();
            // The live publisher owns file leases. End that owner before another engine
            // edits its rows, then retain a new pre-race snapshot for the reload check.
            drop(setup);
            let mut setup =
                SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
            assert_eq!(setup.services().len(), 2);
            assert!(
                setup
                    .services()
                    .iter()
                    .any(|service| service.id == removed.id)
            );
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
            assert!(
                setup
                    .services()
                    .iter()
                    .any(|service| service.id == removed.id)
            );
            // Even a publisher created before removal must reload, not recreate its stale tunnel.
            setup.publish_all().await.unwrap();
            let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
            let tunnels = client.tunnels().await.unwrap();
            assert_eq!(tunnels.len(), 1);
            assert_eq!(tunnels[0].id, kept.id);
        });
        // Join the server even when an assertion in the exercise panics.
        let outcome = exercise.await;
        server_task.abort();
        let cleanup = tokio::time::timeout(std::time::Duration::from_secs(3), server_task).await;
        outcome.expect("concurrent remove/update exercise failed");
        assert!(matches!(cleanup, Ok(Err(error)) if error.is_cancelled()));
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
        confirm_owned_fixture(&mut engine, &pending.id).await;
        let disabled_bytes = std::fs::read(root.path().join("config.json")).unwrap();
        engine.publish_all().await.unwrap();
        assert_eq!(
            std::fs::read(root.path().join("config.json")).unwrap(),
            disabled_bytes
        );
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
    async fn legacy_invalid_names_can_be_removed_after_an_offline_attempt() {
        for name in ["x".repeat(257), "   ".into()] {
            let root = tempfile::tempdir().unwrap();
            let provider = tempfile::tempdir().unwrap();
            let endpoint = provider.path().join("centeral.sock.json");
            let id = SshEngine::new_service_id();
            let config = Config {
                services: vec![ServiceConfig {
                    terminal_protocol: None,
                    id: id.clone(),
                    name: name.clone(),
                    host: "127.0.0.1".into(),
                    port: 22,
                    group_ids: vec![],
                    enabled: true,
                    owner: None,
                }],
            };
            let config_path = root.path().join("config.json");
            let before = serde_json::to_vec_pretty(&config).unwrap();
            std::fs::write(&config_path, &before).unwrap();
            let mut engine =
                SshEngine::open_with_endpoint(root.path().into(), endpoint.clone()).unwrap();
            // A blank retry must validate the inherited legacy name before changing anything.
            assert!(
                engine
                    .add_or_update_service(&id, "", "127.0.0.1", 2222, vec![])
                    .await
                    .is_err()
            );
            assert_eq!(engine.services(), config.services.as_slice());
            assert_eq!(std::fs::read(&config_path).unwrap(), before);
            assert!(engine.remove_service(&id).await.is_err());
            let pending = SshEngine::open(root.path().into()).unwrap();
            assert_eq!(pending.services().len(), 1);
            assert_eq!(pending.services()[0].id, id);
            assert_eq!(pending.services()[0].name, name);
            assert!(!pending.services()[0].enabled);

            let service =
                centeral::service::CenteralService::open(provider.path().join("data")).unwrap();
            let server = centeral_sdk::Server::bind(&endpoint, service)
                .await
                .unwrap();
            let server_task = tokio::spawn(server.run());
            let client = Client::connect_to(APP_ID, &endpoint).await.unwrap();
            register(&client).await.unwrap();
            // An older valid publication may still own this tunnel after an invalid rename.
            client
                .register_tunnel(&id, "Earlier name", TunnelTransport::Tcp, "127.0.0.1", 22)
                .await
                .unwrap();
            confirm_owned_fixture(&mut engine, &id).await;
            let disabled_bytes = std::fs::read(&config_path).unwrap();
            engine.publish_all().await.unwrap();
            assert_eq!(std::fs::read(&config_path).unwrap(), disabled_bytes);
            assert_eq!(client.tunnels().await.unwrap()[0].id, id);
            // Disabled history is settled only by this explicit owned removal.
            engine.remove_service(&id).await.unwrap();
            assert!(client.tunnels().await.unwrap().is_empty());
            let resources = client.list_resources().await.unwrap();
            let resource = resources
                .iter()
                .find(|resource| resource.key.app_id == APP_ID)
                .unwrap();
            let bytes = client
                .kv_get(&resource.key.resource_id, RECORD_KEY)
                .await
                .unwrap()
                .unwrap();
            let record: HostRecord = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record.service_id, id);
            assert_eq!(record.tunnel_id, id);
            assert_eq!(record.name, "Shell");
            assert!(!record.active);

            assert!(
                SshEngine::open(root.path().into())
                    .unwrap()
                    .services()
                    .is_empty()
            );
            server_task.abort();
        }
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
        // Unowned historical intent cannot silently adopt the available account.
        let legacy_bytes = std::fs::read(config.path().join("config.json")).unwrap();
        let skipped = engine.publish_all().await.unwrap();
        assert_eq!(skipped.skipped.len(), 1);
        assert!(skipped.skipped[0].contains(&exposed.id));
        assert_eq!(
            std::fs::read(config.path().join("config.json")).unwrap(),
            legacy_bytes
        );
        assert!(client.tunnels().await.unwrap().is_empty());
        confirm_owned_fixture(&mut engine, &exposed.id).await;
        let confirmed = engine.services()[0].clone();
        assert_eq!(
            confirmed,
            ServiceConfig {
                owner: Some(engine.current_owner().await.unwrap()),
                ..exposed.clone()
            }
        );
        assert_eq!(
            SshEngine::open(config.path().into()).unwrap().services(),
            std::slice::from_ref(&confirmed)
        );
        assert!(engine.publish_all().await.unwrap().skipped.is_empty());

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
    async fn confirm_owned_fixture(engine: &mut SshEngine, id: &str) {
        let expected = engine
            .services()
            .iter()
            .find(|service| service.id == id)
            .unwrap()
            .clone();
        assert!(expected.owner.is_none());
        let owner = engine.current_owner().await.unwrap();
        engine
            .confirm_service_owner(&expected, &owner)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn persisted_owner_survives_account_turnover_and_restart_without_retargeting_cleanup() {
        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let endpoint = provider.path().join("owned-provider.json");
        let data_a = provider.path().join("account-a");
        let data_b = provider.path().join("account-b");
        // JoinSet owns every private server even if an assertion unwinds this test.
        let mut servers = tokio::task::JoinSet::new();
        let server_a = centeral_sdk::Server::bind(
            &endpoint,
            centeral::service::CenteralService::open(data_a.clone()).unwrap(),
        )
        .await
        .unwrap();
        let (stop_a, stopped_a) = tokio::sync::oneshot::channel();
        servers.spawn(server_a.run_until(async {
            let _ = stopped_a.await;
        }));
        let mut first =
            SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
        let owner_a = first.current_owner().await.unwrap();
        let id_a = SshEngine::new_service_id();
        let saved_a = first
            .add_or_update_service_owned(
                &id_a,
                "Owned shell A",
                "127.0.0.1",
                2222,
                vec![],
                owner_a.clone(),
            )
            .await
            .unwrap();
        assert!(first.publish_all().await.unwrap().skipped.is_empty());
        let client_a = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        let tunnels = client_a.tunnels().await.unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, id_a);
        assert_eq!(saved_a.owner.as_ref(), Some(&owner_a));
        let config_path = config.path().join("config.json");
        let saved_bytes = std::fs::read(&config_path).unwrap();
        drop(client_a);
        drop(first);
        stop_a.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        assert!(servers.is_empty());

        let server_b = centeral_sdk::Server::bind(
            &endpoint,
            centeral::service::CenteralService::open(data_b).unwrap(),
        )
        .await
        .unwrap();
        let (stop_b, stopped_b) = tokio::sync::oneshot::channel();
        servers.spawn(server_b.run_until(async {
            let _ = stopped_b.await;
        }));
        let mut foreign =
            SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
        let owner_b = foreign.current_owner().await.unwrap();
        assert_ne!(owner_a.account_id, owner_b.account_id);
        let skipped = foreign.publish_all().await.unwrap();
        assert_eq!(skipped.skipped.len(), 1);
        assert!(skipped.skipped[0].contains(&id_a));
        assert!(skipped.skipped[0].contains(&owner_a.account_id));
        assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);
        assert!(
            foreign
                .add_or_update_service_owned(
                    &id_a,
                    "Retarget attempt",
                    "127.0.0.1",
                    3333,
                    vec![],
                    owner_b.clone()
                )
                .await
                .is_err()
        );
        assert!(
            foreign
                .confirm_service_owner(&saved_a, &owner_b)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);
        assert_eq!(foreign.services(), std::slice::from_ref(&saved_a));
        let client_b = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        assert!(client_b.tunnels().await.unwrap().is_empty());
        assert!(client_b.list_resources().await.unwrap().is_empty());

        let id_b = SshEngine::new_service_id();
        let saved_b = foreign
            .add_or_update_service_owned(
                &id_b,
                "Owned shell B",
                "127.0.0.1",
                3333,
                vec![],
                owner_b.clone(),
            )
            .await
            .unwrap();
        let mixed = foreign.publish_all().await.unwrap();
        assert_eq!(mixed.skipped.len(), 1);
        assert!(mixed.skipped[0].contains(&id_a));
        let tunnels_b = client_b.tunnels().await.unwrap();
        assert_eq!(tunnels_b.len(), 1);
        assert_eq!(tunnels_b[0].id, id_b);
        let resource_b = format!("hosts/{}/{}", owner_b.device_id, id_b);
        let bytes_b = client_b
            .kv_get(&resource_b, RECORD_KEY)
            .await
            .unwrap()
            .unwrap();
        let record_b: HostRecord = serde_json::from_slice(&bytes_b).unwrap();
        assert!(record_b.active);
        assert_eq!(record_b.account_id, owner_b.account_id);
        assert_eq!(record_b.service_id, id_b);
        assert!(foreign.remove_service(&id_a).await.is_err());
        let disabled_a = ServiceConfig {
            enabled: false,
            ..saved_a.clone()
        };
        let reopened = SshEngine::open(config.path().into()).unwrap();
        assert_eq!(reopened.services(), &[disabled_a.clone(), saved_b.clone()]);
        assert_eq!(
            client_b
                .kv_get(&resource_b, RECORD_KEY)
                .await
                .unwrap()
                .unwrap(),
            bytes_b
        );
        let disabled_bytes = std::fs::read(&config_path).unwrap();
        foreign.publish_all().await.unwrap();
        assert_eq!(std::fs::read(&config_path).unwrap(), disabled_bytes);
        assert_eq!(client_b.tunnels().await.unwrap()[0].id, id_b);
        drop(client_b);
        drop(foreign);
        stop_b.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        assert!(servers.is_empty());

        let server_a = centeral_sdk::Server::bind(
            &endpoint,
            centeral::service::CenteralService::open(data_a).unwrap(),
        )
        .await
        .unwrap();
        let (stop_a, stopped_a) = tokio::sync::oneshot::channel();
        servers.spawn(server_a.run_until(async {
            let _ = stopped_a.await;
        }));
        let mut resumed =
            SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
        assert_eq!(resumed.current_owner().await.unwrap(), owner_a);
        assert_eq!(resumed.services(), &[disabled_a, saved_b.clone()]);
        let skipped = resumed.publish_all().await.unwrap();
        assert_eq!(skipped.skipped.len(), 1);
        assert!(skipped.skipped[0].contains(&id_b));
        assert_eq!(std::fs::read(&config_path).unwrap(), disabled_bytes);
        let client_a = Client::connect_to(APP_ID, &endpoint).await.unwrap();
        // A refresh neither republishes nor retires the disabled saved history.
        assert_eq!(client_a.tunnels().await.unwrap()[0].id, id_a);
        resumed.remove_service(&id_a).await.unwrap();
        assert!(client_a.tunnels().await.unwrap().is_empty());
        let resource_a = format!("hosts/{}/{}", owner_a.device_id, id_a);
        let bytes = client_a
            .kv_get(&resource_a, RECORD_KEY)
            .await
            .unwrap()
            .unwrap();
        let record: HostRecord = serde_json::from_slice(&bytes).unwrap();
        assert!(!record.active);
        assert_eq!(record.account_id, owner_a.account_id);
        assert_eq!(record.device_id, owner_a.device_id);
        assert_eq!(record.service_id, id_a);
        assert_eq!(record.tunnel_id, id_a);
        assert_eq!(
            SshEngine::open(config.path().into()).unwrap().services(),
            std::slice::from_ref(&saved_b)
        );
        stop_a.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        assert!(servers.is_empty());
    }
    #[tokio::test]
    async fn successful_refresh_restores_owned_shell_after_unobserved_provider_restart() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountedProvider {
            client: Arc<Client>,
            registrations: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for CountedProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                let controlled = matches!(
                    &request,
                    Request::RegisterTunnel(registration)
                        | Request::PrepareControlledTunnelPublication(registration)
                        if registration.control_capability.is_some()
                );
                let response = crate::lease_regressions::forward_fixture_request(
                    &self.client,
                    app_id,
                    request,
                )
                .await;
                if controlled
                    && matches!(
                        &response,
                        Response::Tunnel(_) | Response::PreparedTunnelPublication(_)
                    )
                {
                    self.registrations.fetch_add(1, Ordering::SeqCst);
                }
                response
            }
        }
        async fn refresh(
            root: &std::path::Path,
            provider: &std::path::Path,
            host: &HostEndpoint,
        ) -> SshEngine {
            let mut engine = SshEngine::open_with_endpoint(root.into(), provider.into()).unwrap();
            let owner = engine.current_owner().await.unwrap();
            if engine.needs_runtime_restore(&owner).await.unwrap() {
                engine.set_controlled_host(host.clone());
                let report = engine.restore_runtime_publications().await.unwrap();
                assert_eq!(report.skipped.len(), 2); // Foreign and unconfirmed, not disabled.
            }
            engine.groups().await.unwrap();
            engine.discover().await.unwrap();
            assert!(!engine.needs_runtime_restore(&owner).await.unwrap());
            engine
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = provider.path().join("provider.json");
        let data = provider.path().join("data");
        let host = HostEndpoint {
            port: 22122,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"c3".repeat(32))
                .unwrap(),
        };
        let mut servers = tokio::task::JoinSet::new();
        let first_registrations = Arc::new(AtomicUsize::new(0));
        let backend = crate::lease_regressions::ProviderBackend::start(data.clone()).await;
        let server = centeral_sdk::Server::bind(
            &path,
            CountedProvider {
                client: backend.client.clone(),
                registrations: first_registrations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut setup = SshEngine::open_with_endpoint(config.path().into(), path.clone()).unwrap();
        let owner = setup.current_owner().await.unwrap();
        let id = SshEngine::new_service_id();
        let owned = setup
            .add_or_update_service_owned(
                &id,
                "Owned",
                "127.0.0.1",
                host.port,
                vec![],
                owner.clone(),
            )
            .await
            .unwrap();
        let untouched = vec![
            ServiceConfig {
                id: SshEngine::new_service_id(),
                owner: Some(ServiceOwner {
                    account_id: "f0".repeat(32),
                    device_id: "foreign".into(),
                }),
                port: 2223,
                ..owned.clone()
            },
            ServiceConfig {
                id: SshEngine::new_service_id(),
                enabled: false,
                port: 2224,
                ..owned.clone()
            },
            ServiceConfig {
                id: SshEngine::new_service_id(),
                owner: None,
                port: 2225,
                ..owned.clone()
            },
        ];
        let mut transaction = ConfigTransaction::begin(config.path().into())
            .await
            .unwrap();
        transaction.config.services.extend(untouched.clone());
        transaction.persist().await.unwrap();
        drop(setup);
        let first = refresh(config.path(), &path, &host).await;
        assert_eq!(&first.services()[1..], untouched.as_slice());
        assert_eq!(first_registrations.load(Ordering::SeqCst), 1);
        let first_client = first.client().await.unwrap();
        let config_path = config.path().join("config.json");
        let saved_bytes = std::fs::read(&config_path).unwrap();
        drop(first);
        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(servers.is_empty());

        // The restart finishes before the next refresh: no failed load sets a retry flag.
        let replacement_registrations = Arc::new(AtomicUsize::new(0));
        let backend = crate::lease_regressions::ProviderBackend::start(data).await;
        let server = centeral_sdk::Server::bind(
            &path,
            CountedProvider {
                client: backend.client.clone(),
                registrations: replacement_registrations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let probe = SshEngine::open_with_endpoint(config.path().into(), path.clone()).unwrap();
        assert_eq!(probe.current_owner().await.unwrap(), owner);
        assert!(!first_client.shares_pinned_provider_generation(&probe.client().await.unwrap()));
        assert!(probe.needs_runtime_restore(&owner).await.unwrap());
        // Account/device ownership, disabled intent, and unconfirmed history are all excluded.
        let mut excluded =
            SshEngine::open_with_endpoint(config.path().into(), path.clone()).unwrap();
        excluded.config.services = untouched.clone();
        assert!(!excluded.needs_runtime_restore(&owner).await.unwrap());
        let second = refresh(config.path(), &path, &host).await;
        assert_eq!(replacement_registrations.load(Ordering::SeqCst), 1);
        assert_eq!(&second.services()[1..], untouched.as_slice());
        assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);
        let third = refresh(config.path(), &path, &host).await;
        assert_eq!(replacement_registrations.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&config_path).unwrap(), saved_bytes);
        let client = third.client().await.unwrap();
        assert_eq!(client.tunnels().await.unwrap().len(), 1);
        // Successful exact-owned-lease retirement proves the replacement
        // Provider's volatile publication exists, beyond its persisted tunnel row.
        crate::lease_regressions::close_retained_lease_for_fixture(&owner, &id).await;
        assert!(client.tunnels().await.unwrap().is_empty());
        RUNTIME_PUBLICATIONS
            .lock()
            .await
            .remove(&(owner.account_id, owner.device_id, id));
        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(servers.is_empty());
    }

    #[tokio::test]
    async fn automatic_restore_preserves_present_publishers_while_repairing_missing_services() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountedProvider {
            client: Arc<Client>,
            registrations: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for CountedProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                let controlled = matches!(
                    &request,
                    Request::RegisterTunnel(registration)
                        | Request::PrepareControlledTunnelPublication(registration)
                        if registration.control_capability.is_some()
                );
                let response = crate::lease_regressions::forward_fixture_request(
                    &self.client,
                    app_id,
                    request,
                )
                .await;
                if controlled
                    && matches!(
                        &response,
                        Response::Tunnel(_) | Response::PreparedTunnelPublication(_)
                    )
                {
                    self.registrations.fetch_add(1, Ordering::SeqCst);
                }
                response
            }
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = provider.path().join("provider.json");
        let host = HostEndpoint {
            port: 22122,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"d4".repeat(32))
                .unwrap(),
        };
        let replacement = HostEndpoint {
            port: 22123,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"e5".repeat(32))
                .unwrap(),
        };
        let registrations = Arc::new(AtomicUsize::new(0));
        let backend =
            crate::lease_regressions::ProviderBackend::start(provider.path().join("data")).await;
        let server = centeral_sdk::Server::bind(
            &path,
            CountedProvider {
                client: backend.client.clone(),
                registrations: registrations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut servers = tokio::task::JoinSet::new();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut engine = SshEngine::open_with_endpoint(config.path().into(), path.clone()).unwrap();
        let owner = engine.current_owner().await.unwrap();
        let ids = [SshEngine::new_service_id(), SshEngine::new_service_id()];
        for (id, name) in ids.iter().zip(["First", "Second"]) {
            engine
                .add_or_update_service_owned(
                    id,
                    name,
                    "127.0.0.1",
                    host.port,
                    vec![],
                    owner.clone(),
                )
                .await
                .unwrap();
        }
        engine.set_controlled_host(host.clone());
        engine.publish_all().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 2);
        let client = engine.client().await.unwrap();

        // A publisher hands off both actual owned leases before an older local
        // publisher replaces them. Retain confirmation history to exercise the
        // same stale-history restore path without bypassing exclusive ownership.
        for service in engine.services() {
            crate::lease_regressions::close_retained_lease_for_fixture(&owner, &service.id).await;
            client
                .register_controlled_tcp_tunnel(
                    &service.id,
                    &service.name,
                    "127.0.0.1",
                    replacement.clone(),
                )
                .await
                .unwrap();
        }
        let mut transaction = ConfigTransaction::begin(config.path().into())
            .await
            .unwrap();
        for service in &mut transaction.config.services {
            service.port = replacement.port;
        }
        transaction.persist().await.unwrap();
        let saved = SshEngine::open(config.path().into())
            .unwrap()
            .services()
            .to_vec();
        assert_eq!(registrations.load(Ordering::SeqCst), 4);
        let replacement_inventory = client.tunnels().await.unwrap();
        assert_eq!(replacement_inventory.len(), 2);
        assert!(
            replacement_inventory
                .iter()
                .all(|tunnel| tunnel.port == replacement.port)
        );
        assert!(!engine.needs_runtime_restore(&owner).await.unwrap());
        engine.restore_runtime_publications().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 4);
        assert_eq!(engine.services(), saved.as_slice());

        // Retiring the current replacement removes only First. Second remains
        // published by the other process and must not be retargeted or registered.
        client
            .remove_controlled_tcp_tunnel(&ids[0], &replacement.capability, None)
            .await
            .unwrap();
        assert!(engine.needs_runtime_restore(&owner).await.unwrap());
        let repaired = engine.restore_runtime_publications().await.unwrap();
        assert!(
            !repaired.cleanup_notices.is_empty(),
            "closed lease did not confirm an inactive record; preserve that warning"
        );
        assert_eq!(registrations.load(Ordering::SeqCst), 5);
        assert_eq!(engine.services()[0].port, host.port);
        assert_eq!(engine.services()[1], saved[1]);
        assert!(!engine.needs_runtime_restore(&owner).await.unwrap());
        engine.restore_runtime_publications().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 5);

        // A retry caused by one uncertain publication remains scoped to that ID.
        RUNTIME_PUBLICATIONS
            .lock()
            .await
            .get_mut(&(
                owner.account_id.clone(),
                owner.device_id.clone(),
                ids[0].clone(),
            ))
            .unwrap()
            .confirmed = false;
        engine.restore_runtime_publications().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 6);
        assert_eq!(engine.services()[1], saved[1]);
        // Exact-capability retirement proves Second still belongs to the other
        // publisher, while First was restored to this process's host endpoint.
        client
            .remove_controlled_tcp_tunnel(&ids[1], &replacement.capability, None)
            .await
            .unwrap();
        crate::lease_regressions::close_retained_lease_for_fixture(&owner, &ids[0]).await;
        assert!(client.tunnels().await.unwrap().is_empty());

        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(servers.is_empty());
        // Cached local confirmation cannot turn an unavailable Provider into
        // authoritative absence, and the failed action leaves saved intent intact.
        let saved_bytes = std::fs::read(config.path().join("config.json")).unwrap();
        assert!(engine.needs_runtime_restore(&owner).await.is_err());
        assert!(engine.restore_runtime_publications().await.is_err());
        assert_eq!(registrations.load(Ordering::SeqCst), 6);
        assert_eq!(
            std::fs::read(config.path().join("config.json")).unwrap(),
            saved_bytes
        );
        for id in ids {
            RUNTIME_PUBLICATIONS.lock().await.remove(&(
                owner.account_id.clone(),
                owner.device_id.clone(),
                id,
            ));
        }
    }

    #[tokio::test]
    async fn local_runtime_retry_succeeds_when_tunnel_listing_is_rejected() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ListingRejectedProvider {
            client: Arc<Client>,
            registrations: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for ListingRejectedProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                if matches!(&request, Request::ListTunnels) {
                    return Response::Error {
                        code: "response_limit".into(),
                        message: "tunnel list response exceeds IPC list budget".into(),
                    };
                }
                let controlled = matches!(
                    &request,
                    Request::RegisterTunnel(registration)
                        | Request::PrepareControlledTunnelPublication(registration)
                        if registration.control_capability.is_some()
                );
                let response = crate::lease_regressions::forward_fixture_request(
                    &self.client,
                    app_id,
                    request,
                )
                .await;
                if controlled
                    && matches!(
                        &response,
                        Response::Tunnel(_) | Response::PreparedTunnelPublication(_)
                    )
                {
                    self.registrations.fetch_add(1, Ordering::SeqCst);
                }
                response
            }
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = provider.path().join("provider.json");
        let host = HostEndpoint {
            port: 22124,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"a6".repeat(32))
                .unwrap(),
        };
        let replacement = HostEndpoint {
            port: 22125,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"b7".repeat(32))
                .unwrap(),
        };
        let registrations = Arc::new(AtomicUsize::new(0));
        let backend =
            crate::lease_regressions::ProviderBackend::start(provider.path().join("data")).await;
        let server = centeral_sdk::Server::bind(
            &path,
            ListingRejectedProvider {
                client: backend.client.clone(),
                registrations: registrations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut servers = tokio::task::JoinSet::new();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut engine = SshEngine::open_with_endpoint(config.path().into(), path).unwrap();
        let owner = engine.current_owner().await.unwrap();
        engine.set_controlled_host(host.clone());
        // No eligible intent requires neither a listing nor a publication.
        assert!(
            engine
                .restore_runtime_publications()
                .await
                .unwrap()
                .skipped
                .is_empty()
        );
        let ids = [SshEngine::new_service_id(), SshEngine::new_service_id()];
        for (id, name) in ids.iter().zip(["Retry", "Preserve"]) {
            engine
                .add_or_update_service_owned(
                    id,
                    name,
                    "127.0.0.1",
                    host.port,
                    vec![],
                    owner.clone(),
                )
                .await
                .unwrap();
        }
        engine.publish_all().await.unwrap();
        let client = engine.client().await.unwrap();
        // Ordinary owner close precedes the successor; live lease replacement is
        // intentionally rejected by the Provider and is not this test's premise.
        crate::lease_regressions::close_retained_lease_for_fixture(&owner, &ids[1]).await;
        client
            .register_controlled_tcp_tunnel(&ids[1], "Preserve", "127.0.0.1", replacement.clone())
            .await
            .unwrap();
        let mut transaction = ConfigTransaction::begin(config.path().into())
            .await
            .unwrap();
        transaction.config.services[1].port = replacement.port;
        let saved_other = transaction.config.services[1].clone();
        transaction.persist().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 3);
        assert!(matches!(
            client.tunnels().await,
            Err(centeral_sdk::Error::Rejected { code, .. }) if code == "response_limit"
        ));

        RUNTIME_PUBLICATIONS
            .lock()
            .await
            .get_mut(&(
                owner.account_id.clone(),
                owner.device_id.clone(),
                ids[0].clone(),
            ))
            .unwrap()
            .confirmed = false;
        assert!(engine.needs_runtime_restore(&owner).await.unwrap());
        engine.restore_runtime_publications().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 4);
        assert_eq!(engine.services()[1], saved_other);
        // Once local work is settled, authoritative absence still requires a
        // successful listing. A rejection is never treated as an empty list.
        assert!(engine.restore_runtime_publications().await.is_err());
        assert_eq!(registrations.load(Ordering::SeqCst), 4);
        client
            .remove_controlled_tcp_tunnel(&ids[1], &replacement.capability, None)
            .await
            .unwrap();
        crate::lease_regressions::close_retained_lease_for_fixture(&owner, &ids[0]).await;
        for id in ids {
            RUNTIME_PUBLICATIONS.lock().await.remove(&(
                owner.account_id.clone(),
                owner.device_id.clone(),
                id,
            ));
        }
        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(servers.is_empty());
    }

    #[tokio::test]
    async fn owned_restore_recovers_provider_restart_without_replacing_other_publishers() {
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountedProvider {
            client: Arc<Client>,
            registrations: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for CountedProvider {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                let controlled = matches!(
                    &request,
                    Request::RegisterTunnel(registration)
                        | Request::PrepareControlledTunnelPublication(registration)
                        if registration.control_capability.is_some()
                );
                let response = crate::lease_regressions::forward_fixture_request(
                    &self.client,
                    app_id,
                    request,
                )
                .await;
                if controlled
                    && matches!(
                        &response,
                        Response::Tunnel(_) | Response::PreparedTunnelPublication(_)
                    )
                {
                    self.registrations.fetch_add(1, Ordering::SeqCst);
                }
                response
            }
        }

        let provider = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = provider.path().join("provider.json");
        let data = provider.path().join("data");
        let host = HostEndpoint {
            port: 22126,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"c8".repeat(32))
                .unwrap(),
        };
        let replacement = HostEndpoint {
            port: 22127,
            capability: centeral_sdk::host_control::ControlCapability::from_hex(&"d9".repeat(32))
                .unwrap(),
        };
        let mut servers = tokio::task::JoinSet::new();
        let backend = crate::lease_regressions::ProviderBackend::start(data.clone()).await;
        let server = centeral_sdk::Server::bind(
            &path,
            CountedProvider {
                client: backend.client.clone(),
                registrations: Arc::new(AtomicUsize::new(0)),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut engine = SshEngine::open_with_endpoint(config.path().into(), path.clone()).unwrap();
        let owner = engine.current_owner().await.unwrap();
        let ids = [SshEngine::new_service_id(), SshEngine::new_service_id()];
        for (id, name) in ids.iter().zip(["Restore", "Replaced"]) {
            engine
                .add_or_update_service_owned(
                    id,
                    name,
                    "127.0.0.1",
                    host.port,
                    vec![],
                    owner.clone(),
                )
                .await
                .unwrap();
        }
        engine.set_controlled_host(host.clone());
        engine.publish_all().await.unwrap();
        let pinned = engine.client().await.unwrap();
        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(
            engine
                .restore_owned_runtime_publications(&owner)
                .await
                .is_err()
        );

        let registrations = Arc::new(AtomicUsize::new(0));
        let backend = crate::lease_regressions::ProviderBackend::start(data).await;
        let server = centeral_sdk::Server::bind(
            &path,
            CountedProvider {
                client: backend.client.clone(),
                registrations: registrations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        servers.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut other = SshEngine::open_with_endpoint(config.path().into(), path).unwrap();
        assert_eq!(other.current_owner().await.unwrap(), owner);
        let client = other.client().await.unwrap();
        assert!(!pinned.shares_pinned_provider_generation(&client));
        assert!(engine.current_owner().await.is_err());
        // Another publisher recovers one original ID first and adds a new service.
        // The retained CLI engine may recover neither one's endpoint for itself.
        client
            .register_controlled_tcp_tunnel(&ids[1], "Replaced", "127.0.0.1", replacement.clone())
            .await
            .unwrap();
        let added = SshEngine::new_service_id();
        other
            .add_or_update_service_owned(
                &added,
                "Added later",
                "127.0.0.1",
                replacement.port,
                vec![],
                owner.clone(),
            )
            .await
            .unwrap();
        client
            .register_controlled_tcp_tunnel(&added, "Added later", "127.0.0.1", replacement.clone())
            .await
            .unwrap();
        let mut transaction = ConfigTransaction::begin(config.path().into())
            .await
            .unwrap();
        transaction.config.services[1].port = replacement.port;
        let untouched = transaction.config.services[1..].to_vec();
        transaction.persist().await.unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 2);
        // Reuse the original engine and host. Its pinned client cannot recover by
        // itself; the scoped method must establish a fresh same-owner client.
        engine
            .restore_owned_runtime_publications(&owner)
            .await
            .unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 3);
        let saved = SshEngine::open(config.path().into()).unwrap();
        assert_eq!(&saved.services()[1..], untouched.as_slice());
        engine
            .restore_owned_runtime_publications(&owner)
            .await
            .unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 3);
        // Retirement also succeeds for an absent row, so first establish the
        // exact restored and preserved inventory after both reconciliation passes.
        let tunnels = client.tunnels().await.unwrap();
        let expected = [
            (ids[0].as_str(), host.port),
            (ids[1].as_str(), replacement.port),
            (added.as_str(), replacement.port),
        ];
        assert_eq!(tunnels.len(), expected.len());
        for (id, port) in expected {
            let tunnel = tunnels
                .iter()
                .find(|tunnel| tunnel.id == id)
                .expect("expected restored or preserved tunnel");
            assert_eq!(tunnel.host, "127.0.0.1");
            assert_eq!(tunnel.port, port);
            assert_eq!(
                tunnel.endpoint_protocol,
                centeral_sdk::protocol::TunnelEndpointProtocol::ControlledStreamV1,
            );
        }
        // With those rows present, exact retirement checks the corresponding
        // runtime capabilities for A and both other-publisher registrations.
        crate::lease_regressions::close_retained_lease_for_fixture(&owner, &ids[0]).await;
        client
            .remove_controlled_tcp_tunnel(&ids[1], &replacement.capability, None)
            .await
            .unwrap();
        client
            .remove_controlled_tcp_tunnel(&added, &replacement.capability, None)
            .await
            .unwrap();
        for id in ids {
            RUNTIME_PUBLICATIONS.lock().await.remove(&(
                owner.account_id.clone(),
                owner.device_id.clone(),
                id,
            ));
        }
        stop.send(()).unwrap();
        servers.join_next().await.unwrap().unwrap().unwrap();
        backend.shutdown().await.unwrap();
        assert!(servers.is_empty());
    }
}

#[cfg(test)]
mod terminal_mode_tests;
