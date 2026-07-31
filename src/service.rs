//! Authenticated local provider used by applications through `centeral-sdk`.

use async_trait::async_trait;
use centeral_sdk::protocol::{
    AccessMode, EntryKind, EntryRecord, GroupRecord, Request, Response, validate_namespace,
};
use centeral_sdk::{Handler, Server};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Notification {
    app_id: String,
    title: String,
    body: String,
    created_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct ServiceState {
    entries: Vec<EntryRecord>,
    #[serde(default)]
    kv: HashMap<String, BTreeMap<String, Vec<u8>>>,
    #[serde(default)]
    notifications: Vec<Notification>,
}

pub struct CenteralService {
    base_path: PathBuf,
    state: Mutex<ServiceState>,
    file_lock: Mutex<()>,
}

impl CenteralService {
    pub fn open(base_path: PathBuf) -> Result<Self, String> {
        let state = load_state(&base_path)?;
        Ok(Self {
            base_path,
            state: Mutex::new(state),
            file_lock: Mutex::new(()),
        })
    }

    fn service_path(&self) -> PathBuf {
        self.base_path.join("service")
    }

    async fn persist(&self, state: &ServiceState) -> Result<(), String> {
        persist_state(&self.base_path, state)
    }

    async fn owned_entry(
        &self,
        app_id: &str,
        namespace: &str,
        expected: &[EntryKind],
    ) -> Result<EntryRecord, Response> {
        let state = self.state.lock().await;
        let entry = state
            .entries
            .iter()
            .find(|entry| entry.namespace == namespace)
            .cloned()
            .ok_or_else(|| rejected("not_found", "entry is not registered"))?;
        if entry.owner_app != app_id {
            return Err(rejected(
                "permission_denied",
                "the entry belongs to another application",
            ));
        }
        if !expected.contains(&entry.kind) {
            return Err(rejected(
                "entry_kind",
                "operation is invalid for this entry",
            ));
        }
        Ok(entry)
    }

    async fn register(
        &self,
        app_id: &str,
        registration: centeral_sdk::protocol::EntryRegistration,
    ) -> Response {
        if !validate_namespace(&registration.namespace) {
            return rejected("namespace", "invalid entry namespace");
        }
        if registration.display_name.trim().is_empty() {
            return rejected("display_name", "display name cannot be empty");
        }
        {
            let state = self.state.lock().await;
            if let Some(existing) = state
                .entries
                .iter()
                .find(|entry| entry.namespace == registration.namespace)
            {
                if existing.owner_app == app_id && existing.kind == registration.kind {
                    return Response::Entry(existing.clone());
                }
                return rejected(
                    "namespace_conflict",
                    "the namespace is already owned or has a different kind",
                );
            }
        }

        let namespace = registration.namespace.clone();
        let kind = registration.kind;
        let path = self.service_path().join("entries").join(&namespace);
        let _backend_guard = self.file_lock.lock().await;
        let public_key = match create_backend(path, kind).await {
            Ok(key) => key,
            Err(error) => return rejected("storage", &error),
        };
        let entry = EntryRecord {
            namespace,
            display_name: registration.display_name.trim().to_string(),
            kind,
            public_key,
            owner_app: app_id.to_string(),
        };
        let mut state = self.state.lock().await;
        if let Some(existing) = state
            .entries
            .iter()
            .find(|current| current.namespace == entry.namespace)
        {
            return Response::Entry(existing.clone());
        }
        state.entries.push(entry.clone());
        if let Err(error) = self.persist(&state).await {
            state
                .entries
                .retain(|item| item.namespace != entry.namespace);
            return rejected("storage", &error);
        }
        Response::Entry(entry)
    }

    async fn file_operation(
        &self,
        app_id: &str,
        namespace: String,
        operation: FileOperation,
    ) -> Response {
        if let Err(response) = self
            .owned_entry(app_id, &namespace, &[EntryKind::Files])
            .await
        {
            return response;
        }
        let _guard = self.file_lock.lock().await;
        let path = self
            .service_path()
            .join("entries")
            .join(namespace)
            .join("drive");
        match run_file_operation(path, operation).await {
            Ok(FileResult::Applied) => Response::Applied,
            Ok(FileResult::Value(value)) => Response::Value(value),
            Err(error) => rejected("storage", &error),
        }
    }

    fn groups(&self) -> Vec<GroupRecord> {
        crate::engine::Engine::new(self.base_path.clone())
            .groups
            .into_iter()
            .map(|group| GroupRecord {
                id: hex::encode(group.id.0),
                name: group.name,
                members: group
                    .members
                    .into_iter()
                    .map(|member| hex::encode(member.0))
                    .collect(),
                shares: group
                    .shares
                    .into_iter()
                    .filter_map(|share| {
                        let public_key = hex::encode(share.entry_id.0);
                        let namespace = load_entries(&self.base_path)
                            .into_iter()
                            .find(|entry| entry.public_key == public_key)?
                            .namespace;
                        Some(centeral_sdk::protocol::EntryShare {
                            namespace,
                            access: match share.access {
                                crate::engine::group::AccessMode::ReadOnly => AccessMode::ReadOnly,
                                crate::engine::group::AccessMode::ReadWrite => {
                                    AccessMode::ReadWrite
                                }
                            },
                        })
                    })
                    .collect(),
            })
            .collect()
    }
}

#[async_trait]
impl Handler for CenteralService {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        match request {
            Request::Ping => Response::Pong,
            Request::RegisterEntry(registration) => self.register(app_id, registration).await,
            Request::ListEntries => {
                let state = self.state.lock().await;
                Response::Entries(
                    state
                        .entries
                        .iter()
                        .filter(|entry| entry.owner_app == app_id)
                        .cloned()
                        .collect(),
                )
            }
            Request::KvPut {
                namespace,
                key,
                value,
            } => {
                if let Err(response) = self
                    .owned_entry(app_id, &namespace, &[EntryKind::Kv, EntryKind::Database])
                    .await
                {
                    return response;
                }
                if let Err(error) = append_kv_operation(
                    self.service_path().join("entries").join(&namespace),
                    &key,
                    Some(&value),
                )
                .await
                {
                    return rejected("storage", &error);
                }
                let mut state = self.state.lock().await;
                state.kv.entry(namespace).or_default().insert(key, value);
                match self.persist(&state).await {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvGet { namespace, key } => {
                if let Err(response) = self
                    .owned_entry(app_id, &namespace, &[EntryKind::Kv, EntryKind::Database])
                    .await
                {
                    return response;
                }
                let state = self.state.lock().await;
                Response::Value(
                    state
                        .kv
                        .get(&namespace)
                        .and_then(|values| values.get(&key))
                        .cloned(),
                )
            }
            Request::KvDelete { namespace, key } => {
                if let Err(response) = self
                    .owned_entry(app_id, &namespace, &[EntryKind::Kv, EntryKind::Database])
                    .await
                {
                    return response;
                }
                if let Err(error) = append_kv_operation(
                    self.service_path().join("entries").join(&namespace),
                    &key,
                    None,
                )
                .await
                {
                    return rejected("storage", &error);
                }
                let mut state = self.state.lock().await;
                if let Some(values) = state.kv.get_mut(&namespace) {
                    values.remove(&key);
                }
                match self.persist(&state).await {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::FilePut {
                namespace,
                path,
                bytes,
            } => {
                self.file_operation(app_id, namespace, FileOperation::Put(path, bytes))
                    .await
            }
            Request::FileGet { namespace, path } => {
                self.file_operation(app_id, namespace, FileOperation::Get(path))
                    .await
            }
            Request::FileDelete { namespace, path } => {
                self.file_operation(app_id, namespace, FileOperation::Delete(path))
                    .await
            }
            Request::ListGroups => {
                let owned: std::collections::HashSet<String> = self
                    .state
                    .lock()
                    .await
                    .entries
                    .iter()
                    .filter(|entry| entry.owner_app == app_id)
                    .map(|entry| entry.namespace.clone())
                    .collect();
                Response::Groups(
                    self.groups()
                        .into_iter()
                        .filter(|group| {
                            group
                                .shares
                                .iter()
                                .any(|share| owned.contains(&share.namespace))
                        })
                        .collect(),
                )
            }
            Request::CreateGroup { .. }
            | Request::AddGroupMember { .. }
            | Request::ShareEntry { .. } => rejected(
                "permission_denied",
                "groups and sharing are managed by the Centeral desktop app",
            ),
            Request::Notify { title, body } => {
                let mut state = self.state.lock().await;
                state.notifications.push(Notification {
                    app_id: app_id.into(),
                    title,
                    body,
                    created_at: unix_millis(),
                });
                if state.notifications.len() > 100 {
                    state.notifications.remove(0);
                }
                match self.persist(&state).await {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
        }
    }
}

pub async fn start(base_path: PathBuf) -> Result<u16, String> {
    let service = CenteralService::open(base_path)?;
    let server = Server::bind(centeral_sdk::default_endpoint_path(), service)
        .await
        .map_err(|error| error.to_string())?;
    let port = server.port().map_err(|error| error.to_string())?;
    tokio::spawn(async move {
        if let Err(error) = server.run().await {
            tracing::error!("Centeral IPC server stopped: {error}");
        }
    });
    Ok(port)
}

pub fn load_entries(base_path: &Path) -> Vec<EntryRecord> {
    load_state(base_path).unwrap_or_default().entries
}

fn state_path(base_path: &Path) -> PathBuf {
    base_path.join("service").join("registry.json")
}

fn load_state(base_path: &Path) -> Result<ServiceState, String> {
    let path = state_path(base_path);
    if !path.exists() {
        return Ok(ServiceState::default());
    }
    let bytes = std::fs::read(path).map_err(|error| format!("read service registry: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("decode service registry: {error}"))
}

fn persist_state(base_path: &Path, state: &ServiceState) -> Result<(), String> {
    let path = state_path(base_path);
    let parent = path
        .parent()
        .ok_or_else(|| "service registry has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("create service data: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|error| format!("encode registry: {error}"))?;
    std::fs::write(&temporary, bytes).map_err(|error| format!("write registry: {error}"))?;
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| format!("replace registry: {error}"))?;
    }
    std::fs::rename(temporary, path).map_err(|error| format!("commit registry: {error}"))
}

async fn create_backend(path: PathBuf, kind: EntryKind) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start storage worker: {error}"))?;
        runtime.block_on(async move {
            match kind {
                EntryKind::Files => {
                    let drive = hyperdrive_rs::Hyperdrive::create(path.join("drive"))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(hex::encode(drive.key()))
                }
                _ => {
                    let core = centeral_core::log::CoreLog::create(path.join("core"))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(hex::encode(core.key()))
                }
            }
        })
    })
    .await
    .map_err(|error| format!("storage worker stopped: {error}"))?
}

async fn append_kv_operation(
    entry_path: PathBuf,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    let block = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "key": key,
        "value": value,
        "timestamp": unix_millis(),
    }))
    .map_err(|error| format!("encode KV operation: {error}"))?;
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start core worker: {error}"))?;
        runtime.block_on(async move {
            let mut core = centeral_core::log::CoreLog::create(entry_path.join("core"))
                .await
                .map_err(|error| error.to_string())?;
            core.append(&block)
                .await
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    })
    .await
    .map_err(|error| format!("core worker stopped: {error}"))?
}

enum FileOperation {
    Put(String, Vec<u8>),
    Get(String),
    Delete(String),
}

enum FileResult {
    Applied,
    Value(Option<Vec<u8>>),
}

async fn run_file_operation(
    drive_path: PathBuf,
    operation: FileOperation,
) -> Result<FileResult, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start drive worker: {error}"))?;
        runtime.block_on(async move {
            let drive = hyperdrive_rs::Hyperdrive::create(drive_path)
                .await
                .map_err(|error| error.to_string())?;
            match operation {
                FileOperation::Put(path, bytes) => {
                    drive
                        .put(&path, &bytes, hyperdrive_rs::PutOptions::default())
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(FileResult::Applied)
                }
                FileOperation::Get(path) => drive
                    .get(&path)
                    .await
                    .map(FileResult::Value)
                    .map_err(|error| error.to_string()),
                FileOperation::Delete(path) => {
                    drive
                        .delete(&path)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(FileResult::Applied)
                }
            }
        })
    })
    .await
    .map_err(|error| format!("drive worker stopped: {error}"))?
}

fn rejected(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{EntryRegistration, Request};

    async fn register(
        service: &CenteralService,
        app: &str,
        namespace: &str,
        kind: EntryKind,
    ) -> EntryRecord {
        match service
            .handle(
                app,
                Request::RegisterEntry(EntryRegistration {
                    namespace: namespace.into(),
                    display_name: namespace.into(),
                    kind,
                }),
            )
            .await
        {
            Response::Entry(entry) => entry,
            response => panic!("registration failed: {response:?}"),
        }
    }

    #[tokio::test]
    async fn namespaces_are_owned_and_registration_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let first = register(
            &service,
            "example.calendar",
            "general.calendar",
            EntryKind::Kv,
        )
        .await;
        let second = register(
            &service,
            "example.calendar",
            "general.calendar",
            EntryKind::Kv,
        )
        .await;
        assert_eq!(first, second);
        assert!(matches!(
            service
                .handle(
                    "other.calendar",
                    Request::RegisterEntry(EntryRegistration {
                        namespace: "general.calendar".into(),
                        display_name: "Other".into(),
                        kind: EntryKind::Kv,
                    })
                )
                .await,
            Response::Error { code, .. } if code == "namespace_conflict"
        ));
    }

    #[tokio::test]
    async fn kv_and_hyperdrive_data_survive_service_restart() {
        let temp = tempfile::tempdir().unwrap();
        {
            let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
            register(
                &service,
                "example.calendar",
                "general.calendar",
                EntryKind::Kv,
            )
            .await;
            assert_eq!(
                service
                    .handle(
                        "example.calendar",
                        Request::KvPut {
                            namespace: "general.calendar".into(),
                            key: "event".into(),
                            value: b"lunch".to_vec(),
                        }
                    )
                    .await,
                Response::Applied
            );
            register(&service, "example.files", "fs.documents", EntryKind::Files).await;
            assert_eq!(
                service
                    .handle(
                        "example.files",
                        Request::FilePut {
                            namespace: "fs.documents".into(),
                            path: "/notes.txt".into(),
                            bytes: b"hello".to_vec(),
                        }
                    )
                    .await,
                Response::Applied
            );
        }
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert_eq!(
            service
                .handle(
                    "example.calendar",
                    Request::KvGet {
                        namespace: "general.calendar".into(),
                        key: "event".into(),
                    }
                )
                .await,
            Response::Value(Some(b"lunch".to_vec()))
        );
        assert_eq!(
            service
                .handle(
                    "example.files",
                    Request::FileGet {
                        namespace: "fs.documents".into(),
                        path: "/notes.txt".into(),
                    }
                )
                .await,
            Response::Value(Some(b"hello".to_vec()))
        );
    }

    #[tokio::test]
    async fn ipc_clients_cannot_impersonate_desktop_acl_management() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "centeral.desktop",
                    Request::CreateGroup {
                        name: "Family".into()
                    }
                )
                .await,
            Response::Error { code, .. } if code == "permission_denied"
        ));
    }

    #[tokio::test]
    async fn real_sdk_client_reaches_provider_over_authenticated_ipc() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = centeral_sdk::Client::connect_to("example.contacts", &endpoint)
            .await
            .unwrap();
        client
            .register_entry("general.contacts", "Contacts", EntryKind::Database)
            .await
            .unwrap();
        client
            .kv_put("general.contacts", "ada", b"+44".to_vec())
            .await
            .unwrap();
        assert_eq!(
            client.kv_get("general.contacts", "ada").await.unwrap(),
            Some(b"+44".to_vec())
        );
        task.abort();
    }
}
