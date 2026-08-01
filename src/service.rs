//! Authenticated local provider used by applications through `centeral-sdk`.

use async_trait::async_trait;
use blake2::{Blake2b512, Digest};
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionPolicy, ConnectionRequestRecord, ConnectionStatus,
    DeviceInvite, DeviceRecord, Event, EventRecord, GroupMember, GroupRecord, GroupRole,
    NotificationRequest, Request, ResourceKey, ResourceKind, ResourceRecord, Response,
    SessionRecord, SessionStatus, SessionTransport, Target, TunnelRecord, TunnelTransport,
    validate_protocol, validate_resource_id,
};
use centeral_sdk::{Handler, Server};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_EVENTS_PER_APP: usize = 1_000;
const MAX_EVENT_POLL: u32 = 1_000;
const MAX_DATAGRAM: usize = u16::MAX as usize;
const MAX_DEVICE_INVITE_LIFETIME_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Clone, Serialize, Deserialize)]
struct StoredDeviceInvite {
    code_hash: String,
    expires_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum PeerFrame {
    Message {
        app_id: String,
        target: Target,
        protocol: String,
        payload: Vec<u8>,
    },
    SessionRequest {
        app_id: String,
        session: SessionRecord,
    },
    SessionState {
        app_id: String,
        session_id: String,
        status: SessionStatus,
    },
    SessionPayload {
        app_id: String,
        session_id: String,
        payload: Vec<u8>,
        datagram: bool,
    },
}

#[derive(Default, Serialize, Deserialize)]
struct ServiceState {
    #[serde(default)]
    local_public_key: String,
    #[serde(default = "default_connection_policy")]
    connection_policy: ConnectionPolicy,
    #[serde(default)]
    apps: Vec<AppRecord>,
    #[serde(default)]
    resources: Vec<ResourceRecord>,
    #[serde(default)]
    kv: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    #[serde(default)]
    logs: BTreeMap<String, Vec<Vec<u8>>>,
    #[serde(default)]
    people: Vec<AccountRecord>,
    #[serde(default)]
    connection_requests: Vec<ConnectionRequestRecord>,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
    #[serde(default)]
    current_device_id: String,
    #[serde(default)]
    device_invites: Vec<StoredDeviceInvite>,
    #[serde(default)]
    groups: Vec<GroupRecord>,
    #[serde(default)]
    sessions: Vec<SessionRecord>,
    #[serde(default)]
    tunnels: Vec<TunnelRecord>,
    #[serde(default)]
    events: HashMap<String, Vec<EventRecord>>,
    #[serde(default)]
    next_event_sequence: u64,
}

fn default_connection_policy() -> ConnectionPolicy {
    ConnectionPolicy::Open
}

#[derive(Clone)]
pub struct CenteralService {
    base_path: PathBuf,
    state: Arc<Mutex<ServiceState>>,
    backend_lock: Arc<Mutex<()>>,
    network: Option<Arc<crate::net::Swarm>>,
    session_peers: Arc<Mutex<HashMap<String, Vec<[u8; 32]>>>>,
}

#[derive(Clone, Default)]
pub struct UiSnapshot {
    pub local_public_key: String,
    pub connection_policy: ConnectionPolicy,
    pub apps: Vec<AppRecord>,
    pub resources: Vec<ResourceRecord>,
    pub people: Vec<AccountRecord>,
    pub connection_requests: Vec<ConnectionRequestRecord>,
    pub groups: Vec<GroupRecord>,
    pub tunnels: Vec<TunnelRecord>,
    pub devices: Vec<DeviceRecord>,
}

impl CenteralService {
    pub fn open(base_path: PathBuf) -> Result<Self, String> {
        let mut state = load_state(&base_path)?;
        if state.local_public_key.is_empty() {
            state.local_public_key = hex::encode(rand::random::<[u8; 32]>());
        }
        if state.current_device_id.is_empty() {
            state.current_device_id = new_device_id();
        }
        if !state
            .devices
            .iter()
            .any(|device| device.id == state.current_device_id)
        {
            let now = unix_millis();
            state.devices.push(DeviceRecord {
                id: state.current_device_id.clone(),
                name: local_device_name(),
                platform: std::env::consts::OS.into(),
                added_at: now,
                last_seen_at: now,
                current: true,
                revoked: false,
            });
        }
        for device in &mut state.devices {
            device.current = device.id == state.current_device_id;
        }
        persist_state(&base_path, &state)?;
        Ok(Self {
            base_path,
            state: Arc::new(Mutex::new(state)),
            backend_lock: Arc::new(Mutex::new(())),
            network: None,
            session_peers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn with_network(mut self, network: Arc<crate::net::Swarm>) -> Self {
        self.network = Some(network);
        self
    }

    async fn run_peer_events(self) {
        let Some(network) = &self.network else {
            return;
        };
        while let Some(incoming) = network.receive().await {
            let crate::net::NetworkEvent::Frame { peer, bytes } = incoming else {
                let crate::net::NetworkEvent::Connected { peer } = incoming else {
                    continue;
                };
                self.handle_peer_connected(peer).await;
                continue;
            };
            let Ok(frame) = serde_json::from_slice(&bytes) else {
                continue;
            };
            self.handle_peer_frame(peer, frame).await;
        }
    }

    async fn handle_peer_frame(&self, peer: [u8; 32], frame: PeerFrame) {
        let mut state = self.state.lock().await;
        match frame {
            PeerFrame::Message {
                app_id,
                target,
                protocol,
                payload,
            } if validate_protocol(&protocol)
                && Self::app_accepts_protocol(&state, &app_id, &protocol) =>
            {
                push_event(
                    &mut state,
                    &app_id,
                    Event::Message {
                        from: hex::encode(peer),
                        target,
                        protocol,
                        payload,
                    },
                )
            }
            PeerFrame::SessionRequest { app_id, session } => {
                if Self::app_accepts_protocol(&state, &app_id, &session.protocol)
                    && !state
                        .sessions
                        .iter()
                        .any(|existing| existing.id == session.id)
                {
                    state.sessions.push(session.clone());
                    self.session_peers
                        .lock()
                        .await
                        .insert(session.id.clone(), vec![peer]);
                    push_event(&mut state, &app_id, Event::SessionRequested(session));
                }
            }
            PeerFrame::SessionState {
                app_id,
                session_id,
                status,
            } => {
                if let Some(session) = state
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == session_id && session.owner_app == app_id)
                {
                    session.status = status;
                    let changed = session.clone();
                    push_event(&mut state, &app_id, Event::SessionChanged(changed));
                }
            }
            PeerFrame::SessionPayload {
                app_id,
                session_id,
                payload,
                datagram,
            } => {
                let valid = state.sessions.iter().any(|session| {
                    session.id == session_id
                        && session.owner_app == app_id
                        && session.status == SessionStatus::Open
                        && session.transport
                            == if datagram {
                                SessionTransport::Datagram
                            } else {
                                SessionTransport::ReliableStream
                            }
                });
                if !valid {
                    return;
                }
                let event = if datagram {
                    Event::SessionDatagram {
                        session_id,
                        payload,
                    }
                } else {
                    Event::SessionData {
                        session_id,
                        payload,
                    }
                };
                push_event(&mut state, &app_id, event);
            }
            PeerFrame::Message { .. } => return,
        }
        if let Err(error) = self.persist(&state) {
            tracing::warn!("persist incoming peer event: {error}");
        }
    }

    fn app_accepts_protocol(state: &ServiceState, app_id: &str, protocol: &str) -> bool {
        state
            .apps
            .iter()
            .any(|app| app.id == app_id && app.protocols.iter().any(|item| item == protocol))
    }

    async fn handle_peer_connected(&self, peer: [u8; 32]) {
        let public_key = hex::encode(peer);
        let mut state = self.state.lock().await;
        let outgoing = state
            .connection_requests
            .iter()
            .position(|request| request.public_key == public_key && !request.incoming);
        if outgoing.is_some() {
            if let Some(index) = outgoing {
                state.connection_requests.remove(index);
            }
            let account =
                upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
            broadcast_event(&mut state, Event::ConnectionChanged(account));
        } else if !state
            .connection_requests
            .iter()
            .any(|request| request.public_key == public_key && request.incoming)
        {
            let request = ConnectionRequestRecord {
                id: new_id(),
                public_key,
                incoming: true,
                message: None,
                created_at: unix_millis(),
            };
            state.connection_requests.push(request.clone());
            broadcast_event(&mut state, Event::ConnectionRequest(request));
        }
        if let Err(error) = self.persist(&state) {
            tracing::warn!("persist peer connection: {error}");
        }
    }

    fn target_peers(state: &ServiceState, target: &Target) -> Vec<[u8; 32]> {
        let keys: Vec<&str> = match target {
            Target::Account { public_key } => vec![public_key],
            Target::Group { group_id } => state
                .groups
                .iter()
                .find(|group| group.id == *group_id)
                .into_iter()
                .flat_map(|group| &group.members)
                .filter(|member| member.public_key != state.local_public_key)
                .map(|member| member.public_key.as_str())
                .collect(),
            Target::Device { device_id } => vec![device_id],
        };
        keys.into_iter()
            .filter_map(|key| hex::decode(key).ok())
            .filter_map(|bytes| bytes.try_into().ok())
            .collect()
    }

    async fn send_peer_frame(&self, peers: Vec<[u8; 32]>, frame: PeerFrame) -> Result<(), String> {
        if peers.is_empty() {
            return Ok(());
        }
        let Some(network) = self.network.as_ref() else {
            return Ok(());
        };
        let bytes =
            serde_json::to_vec(&frame).map_err(|error| format!("encode peer frame: {error}"))?;
        for peer in peers {
            network.send(peer, bytes.clone()).await?;
        }
        Ok(())
    }

    pub async fn set_local_public_key(&self, public_key: String) -> Result<(), String> {
        validate_public_key(&public_key)?;
        let mut state = self.state.lock().await;
        state.local_public_key = public_key;
        self.persist(&state)
    }

    fn service_path(&self) -> PathBuf {
        self.base_path.join("service")
    }

    fn persist(&self, state: &ServiceState) -> Result<(), String> {
        persist_state(&self.base_path, state)
    }

    async fn register_resource(
        &self,
        app_id: &str,
        registration: centeral_sdk::protocol::ResourceRegistration,
    ) -> Response {
        if !validate_resource_id(&registration.id) {
            return rejected(
                "resource_id",
                "resource id cannot be empty or exceed 1024 bytes",
            );
        }
        if registration.display_name.trim().is_empty() {
            return rejected("display_name", "display name cannot be empty");
        }
        let key = ResourceKey {
            app_id: app_id.to_string(),
            resource_id: registration.id,
        };
        {
            let state = self.state.lock().await;
            if let Some(existing) = state.resources.iter().find(|item| item.key == key) {
                if existing.kind == registration.kind {
                    return Response::Resource(existing.clone());
                }
                return rejected(
                    "resource_conflict",
                    "the resource is already registered with another kind",
                );
            }
        }

        let _guard = self.backend_lock.lock().await;
        let path = self.resource_path(&key);
        let public_key = match create_backend(path, registration.kind).await {
            Ok(key) => key,
            Err(error) => return rejected("storage", &error),
        };
        let resource = ResourceRecord {
            key,
            display_name: registration.display_name.trim().to_string(),
            kind: registration.kind,
            public_key,
            metadata: registration.metadata,
        };
        let mut state = self.state.lock().await;
        if let Some(existing) = state.resources.iter().find(|item| item.key == resource.key) {
            return Response::Resource(existing.clone());
        }
        state.resources.push(resource.clone());
        push_event(&mut state, app_id, Event::ResourceChanged(resource.clone()));
        match self.persist(&state) {
            Ok(()) => Response::Resource(resource),
            Err(error) => rejected("storage", &error),
        }
    }

    fn resource_path(&self, key: &ResourceKey) -> PathBuf {
        self.service_path().join("resources").join(storage_id(key))
    }

    async fn owned_resource(
        &self,
        app_id: &str,
        resource_id: &str,
        kinds: &[ResourceKind],
    ) -> Result<ResourceRecord, Response> {
        let state = self.state.lock().await;
        let resource = state
            .resources
            .iter()
            .find(|item| item.key.app_id == app_id && item.key.resource_id == resource_id)
            .cloned()
            .ok_or_else(|| rejected("not_found", "application resource is not registered"))?;
        if !kinds.contains(&resource.kind) {
            return Err(rejected(
                "resource_kind",
                "operation is invalid for this resource kind",
            ));
        }
        Ok(resource)
    }

    async fn file_operation(
        &self,
        app_id: &str,
        resource_id: String,
        operation: FileOperation,
    ) -> Response {
        let resource = match self
            .owned_resource(
                app_id,
                &resource_id,
                &[ResourceKind::Hyperdrive, ResourceKind::BlobStore],
            )
            .await
        {
            Ok(resource) => resource,
            Err(response) => return response,
        };
        let _guard = self.backend_lock.lock().await;
        let drive_path = self.resource_path(&resource.key).join("drive");
        match run_file_operation(drive_path, operation).await {
            Ok(FileResult::Applied) => Response::Applied,
            Ok(FileResult::Value(value)) => Response::Value(value),
            Err(error) => rejected("storage", &error),
        }
    }

    async fn create_group(&self, app_id: &str, name: String) -> Response {
        if name.trim().is_empty() {
            return rejected("group_name", "group name cannot be empty");
        }
        let mut state = self.state.lock().await;
        let group = GroupRecord {
            id: hex::encode(rand::random::<[u8; 32]>()),
            name: name.trim().to_string(),
            members: vec![GroupMember {
                public_key: state.local_public_key.clone(),
                role: GroupRole::Admin,
            }],
            resources: Vec::new(),
            created_at: unix_millis(),
        };
        state.groups.push(group.clone());
        push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
        match self.persist(&state) {
            Ok(()) => Response::Group(group),
            Err(error) => rejected("storage", &error),
        }
    }

    fn ensure_group_admin(state: &ServiceState, group_id: &str) -> Result<usize, Box<Response>> {
        let index = state
            .groups
            .iter()
            .position(|group| group.id == group_id)
            .ok_or_else(|| Box::new(rejected("not_found", "group does not exist")))?;
        let is_admin = state.groups[index].members.iter().any(|member| {
            member.public_key == state.local_public_key && member.role == GroupRole::Admin
        });
        if !is_admin {
            return Err(Box::new(rejected(
                "permission_denied",
                "the local account is not a group admin",
            )));
        }
        Ok(index)
    }

    fn validate_target(state: &ServiceState, target: &Target) -> Result<(), Box<Response>> {
        match target {
            Target::Account { public_key } => {
                if state.people.iter().any(|account| {
                    account.public_key == *public_key
                        && account.status == ConnectionStatus::Connected
                }) {
                    Ok(())
                } else {
                    Err(Box::new(rejected(
                        "not_connected",
                        "account is not connected",
                    )))
                }
            }
            Target::Group { group_id } => {
                if state.groups.iter().any(|group| group.id == *group_id) {
                    Ok(())
                } else {
                    Err(Box::new(rejected("not_found", "group does not exist")))
                }
            }
            Target::Device { device_id } => {
                if state
                    .devices
                    .iter()
                    .any(|device| device.id == *device_id && !device.revoked)
                {
                    Ok(())
                } else {
                    Err(Box::new(rejected(
                        "not_found",
                        "device does not exist or has been revoked",
                    )))
                }
            }
        }
    }

    fn update_session(
        state: &mut ServiceState,
        app_id: &str,
        session_id: &str,
        status: SessionStatus,
    ) -> Response {
        let Some(index) = state
            .sessions
            .iter()
            .position(|session| session.id == session_id && session.owner_app == app_id)
        else {
            return rejected("not_found", "session does not exist for this application");
        };
        state.sessions[index].status = status;
        let session = state.sessions[index].clone();
        push_event(state, app_id, Event::SessionChanged(session));
        Response::Applied
    }

    async fn change_session(
        &self,
        app_id: &str,
        session_id: &str,
        status: SessionStatus,
    ) -> Response {
        let mut state = self.state.lock().await;
        let response = Self::update_session(&mut state, app_id, session_id, status);
        if response != Response::Applied {
            return response;
        }
        if let Err(error) = self.persist(&state) {
            return rejected("storage", &error);
        }
        drop(state);
        let peers = self
            .session_peers
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        match self
            .send_peer_frame(
                peers,
                PeerFrame::SessionState {
                    app_id: app_id.into(),
                    session_id: session_id.into(),
                    status,
                },
            )
            .await
        {
            Ok(()) => Response::Applied,
            Err(error) => rejected("network", &error),
        }
    }

    async fn send_session_payload(
        &self,
        app_id: &str,
        session_id: String,
        payload: Vec<u8>,
        datagram: bool,
    ) -> Response {
        let mut state = self.state.lock().await;
        let Some(session) = state
            .sessions
            .iter()
            .find(|session| session.id == session_id && session.owner_app == app_id)
        else {
            return rejected("not_found", "session does not exist");
        };
        let expected = if datagram {
            SessionTransport::Datagram
        } else {
            SessionTransport::ReliableStream
        };
        if session.status != SessionStatus::Open || session.transport != expected {
            return rejected("session_state", "session is not open for this transport");
        }
        let event = if datagram {
            Event::SessionDatagram {
                session_id: session_id.clone(),
                payload: payload.clone(),
            }
        } else {
            Event::SessionData {
                session_id: session_id.clone(),
                payload: payload.clone(),
            }
        };
        push_event(&mut state, app_id, event);
        if let Err(error) = self.persist(&state) {
            return rejected("storage", &error);
        }
        drop(state);
        let peers = self
            .session_peers
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap_or_default();
        match self
            .send_peer_frame(
                peers,
                PeerFrame::SessionPayload {
                    app_id: app_id.into(),
                    session_id,
                    payload,
                    datagram,
                },
            )
            .await
        {
            Ok(()) => Response::Applied,
            Err(error) => rejected("network", &error),
        }
    }

    #[cfg(test)]
    async fn inject_connection_request(
        &self,
        public_key: &str,
        message: Option<String>,
    ) -> Result<String, String> {
        validate_public_key(public_key)?;
        let mut state = self.state.lock().await;
        let id = new_id();
        state.connection_requests.push(ConnectionRequestRecord {
            id: id.clone(),
            public_key: public_key.into(),
            incoming: true,
            message,
            created_at: unix_millis(),
        });
        self.persist(&state)?;
        Ok(id)
    }
}

#[async_trait]
impl Handler for CenteralService {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => {
                let state = self.state.lock().await;
                Response::Identity {
                    public_key: state.local_public_key.clone(),
                    connection_policy: state.connection_policy,
                }
            }
            Request::RegisterApp(registration) => {
                if registration.display_name.trim().is_empty()
                    || registration
                        .protocols
                        .iter()
                        .any(|id| !validate_protocol(id))
                {
                    return rejected("app_registration", "invalid app name or protocol id");
                }
                let mut state = self.state.lock().await;
                let app = AppRecord {
                    id: app_id.into(),
                    display_name: registration.display_name.trim().into(),
                    protocols: registration.protocols,
                };
                if let Some(existing) = state.apps.iter_mut().find(|item| item.id == app_id) {
                    *existing = app.clone();
                } else {
                    state.apps.push(app.clone());
                }
                match self.persist(&state) {
                    Ok(()) => Response::App(app),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::UnregisterApp => {
                let mut state = self.state.lock().await;
                if !state.apps.iter().any(|app| app.id == app_id) {
                    return rejected("not_found", "application registration does not exist");
                }
                let removed_resources = state
                    .resources
                    .iter()
                    .filter(|resource| resource.key.app_id == app_id)
                    .map(|resource| resource.key.clone())
                    .collect::<Vec<_>>();
                state.apps.retain(|app| app.id != app_id);
                state
                    .resources
                    .retain(|resource| resource.key.app_id != app_id);
                for key in &removed_resources {
                    let storage = storage_id(key);
                    state.kv.remove(&storage);
                    state.logs.remove(&storage);
                }
                for group in &mut state.groups {
                    group.resources.retain(|resource| resource.app_id != app_id);
                }
                state.tunnels.retain(|tunnel| tunnel.owner_app != app_id);
                state.sessions.retain(|session| session.owner_app != app_id);
                state.events.remove(app_id);
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                for key in removed_resources {
                    match tokio::fs::remove_dir_all(self.resource_path(&key)).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return rejected("storage", &error.to_string()),
                    }
                }
                Response::Applied
            }
            Request::RegisterResource(registration) => {
                self.register_resource(app_id, registration).await
            }
            Request::ListResources => {
                let state = self.state.lock().await;
                Response::Resources(
                    state
                        .resources
                        .iter()
                        .filter(|resource| resource.key.app_id == app_id)
                        .cloned()
                        .collect(),
                )
            }

            Request::GetConnectionPolicy => {
                Response::ConnectionPolicy(self.state.lock().await.connection_policy)
            }
            Request::SetConnectionPolicy(policy) => {
                let mut state = self.state.lock().await;
                state.connection_policy = policy;
                applied(self.persist(&state))
            }
            Request::ListPeople => Response::People(self.state.lock().await.people.clone()),
            Request::ListConnectionRequests => {
                Response::ConnectionRequests(self.state.lock().await.connection_requests.clone())
            }
            Request::Connect {
                public_key,
                message,
            } => {
                if let Err(error) = validate_public_key(&public_key) {
                    return rejected("public_key", &error);
                }
                if let Some(network) = &self.network {
                    let bytes: [u8; 32] = hex::decode(&public_key)
                        .expect("validated public key is hexadecimal")
                        .try_into()
                        .expect("validated public key contains 32 bytes");
                    if let Err(error) = network.connect_account(bytes).await {
                        return rejected("network", &error);
                    }
                }
                let mut state = self.state.lock().await;
                if public_key == state.local_public_key {
                    return rejected("public_key", "cannot connect the account to itself");
                }
                if state.people.iter().any(|person| {
                    person.public_key == public_key && person.status == ConnectionStatus::Connected
                }) {
                    return Response::Applied;
                }
                let mutual = state
                    .connection_requests
                    .iter()
                    .position(|item| item.public_key == public_key && item.incoming);
                if let Some(index) = mutual {
                    state.connection_requests.remove(index);
                    let account =
                        upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
                    push_event(&mut state, app_id, Event::ConnectionChanged(account));
                } else if !state
                    .connection_requests
                    .iter()
                    .any(|item| item.public_key == public_key && !item.incoming)
                {
                    state.connection_requests.push(ConnectionRequestRecord {
                        id: new_id(),
                        public_key,
                        incoming: false,
                        message,
                        created_at: unix_millis(),
                    });
                }
                applied(self.persist(&state))
            }
            Request::RespondToConnection { request_id, accept } => {
                let mut state = self.state.lock().await;
                let Some(index) = state
                    .connection_requests
                    .iter()
                    .position(|item| item.id == request_id && item.incoming)
                else {
                    return rejected("not_found", "incoming connection request does not exist");
                };
                let request = state.connection_requests.remove(index);
                if accept {
                    let account = upsert_person(
                        &mut state.people,
                        &request.public_key,
                        ConnectionStatus::Connected,
                    );
                    push_event(&mut state, app_id, Event::ConnectionChanged(account));
                }
                applied(self.persist(&state))
            }
            Request::Disconnect { public_key } => {
                let mut state = self.state.lock().await;
                state
                    .people
                    .retain(|account| account.public_key != public_key);
                state
                    .connection_requests
                    .retain(|request| request.public_key != public_key);
                applied(self.persist(&state))
            }

            Request::ListDevices => {
                let mut state = self.state.lock().await;
                let current_device_id = state.current_device_id.clone();
                if let Some(device) = state
                    .devices
                    .iter_mut()
                    .find(|device| device.id == current_device_id)
                {
                    device.last_seen_at = unix_millis();
                }
                let devices = state.devices.clone();
                match self.persist(&state) {
                    Ok(()) => Response::Devices(devices),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::CreateDeviceInvite { expires_in_ms } => {
                if expires_in_ms == 0 {
                    return rejected("invite_expiry", "invite lifetime must be greater than zero");
                }
                let mut state = self.state.lock().await;
                let now = unix_millis();
                state
                    .device_invites
                    .retain(|invite| invite.expires_at > now);
                let invite = DeviceInvite {
                    account_public_key: state.local_public_key.clone(),
                    code: format_device_invite_code(),
                    expires_at: now + expires_in_ms.min(MAX_DEVICE_INVITE_LIFETIME_MS),
                };
                state.device_invites.push(StoredDeviceInvite {
                    code_hash: hash_device_invite(&invite.code),
                    expires_at: invite.expires_at,
                });
                match self.persist(&state) {
                    Ok(()) => Response::DeviceInvite(invite),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::JoinDeviceInvite {
                code,
                device_name,
                platform,
            } => {
                if device_name.trim().is_empty() || platform.trim().is_empty() {
                    return rejected("device", "device name and platform cannot be empty");
                }
                let mut state = self.state.lock().await;
                let now = unix_millis();
                let Some(index) = state.device_invites.iter().position(|invite| {
                    invite.code_hash == hash_device_invite(&code) && invite.expires_at > now
                }) else {
                    return rejected(
                        "device_invite",
                        "invite is invalid, expired, or already used",
                    );
                };
                state.device_invites.remove(index);
                let device = DeviceRecord {
                    id: new_device_id(),
                    name: device_name.trim().into(),
                    platform: platform.trim().into(),
                    added_at: now,
                    last_seen_at: now,
                    current: false,
                    revoked: false,
                };
                state.devices.push(device.clone());
                broadcast_event(&mut state, Event::DeviceChanged(device.clone()));
                match self.persist(&state) {
                    Ok(()) => Response::Device(device),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::RenameDevice { device_id, name } => {
                if name.trim().is_empty() {
                    return rejected("device_name", "device name cannot be empty");
                }
                let mut state = self.state.lock().await;
                let Some(device) = state
                    .devices
                    .iter_mut()
                    .find(|device| device.id == device_id && !device.revoked)
                else {
                    return rejected("not_found", "active device does not exist");
                };
                device.name = name.trim().into();
                let changed = device.clone();
                broadcast_event(&mut state, Event::DeviceChanged(changed));
                applied(self.persist(&state))
            }
            Request::RevokeDevice { device_id } => {
                let mut state = self.state.lock().await;
                if device_id == state.current_device_id {
                    return rejected("current_device", "the current device cannot revoke itself");
                }
                let Some(device) = state
                    .devices
                    .iter_mut()
                    .find(|device| device.id == device_id && !device.revoked)
                else {
                    return rejected("not_found", "active device does not exist");
                };
                device.revoked = true;
                let changed = device.clone();
                broadcast_event(&mut state, Event::DeviceChanged(changed));
                applied(self.persist(&state))
            }

            Request::ListGroups => Response::Groups(self.state.lock().await.groups.clone()),
            Request::CreateGroup { name } => self.create_group(app_id, name).await,
            Request::DeleteGroup { group_id } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                state.groups.remove(index);
                let target = Target::Group {
                    group_id: group_id.clone(),
                };
                for tunnel in &mut state.tunnels {
                    tunnel.allowed.retain(|allowed| allowed != &target);
                }
                state.sessions.retain(|session| session.target != target);
                applied(self.persist(&state))
            }
            Request::AddGroupMember {
                group_id,
                public_key,
                role,
            } => {
                if let Err(error) = validate_public_key(&public_key) {
                    return rejected("public_key", &error);
                }
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if let Some(member) = state.groups[index]
                    .members
                    .iter_mut()
                    .find(|member| member.public_key == public_key)
                {
                    member.role = role;
                } else {
                    state.groups[index]
                        .members
                        .push(GroupMember { public_key, role });
                }
                let group = state.groups[index].clone();
                push_event(&mut state, app_id, Event::GroupChanged(group));
                applied(self.persist(&state))
            }
            Request::RemoveGroupMember {
                group_id,
                public_key,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if public_key == state.local_public_key {
                    return rejected("permission_denied", "cannot remove the local group admin");
                }
                state.groups[index]
                    .members
                    .retain(|member| member.public_key != public_key);
                let group = state.groups[index].clone();
                push_event(&mut state, app_id, Event::GroupChanged(group));
                applied(self.persist(&state))
            }
            Request::SetGroupRole {
                group_id,
                public_key,
                role,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                let Some(member) = state.groups[index]
                    .members
                    .iter_mut()
                    .find(|member| member.public_key == public_key)
                else {
                    return rejected("not_found", "group member does not exist");
                };
                member.role = role;
                let group = state.groups[index].clone();
                push_event(&mut state, app_id, Event::GroupChanged(group));
                applied(self.persist(&state))
            }
            Request::ShareResource {
                group_id,
                resource_id,
            } => {
                let mut state = self.state.lock().await;
                let key = ResourceKey {
                    app_id: app_id.into(),
                    resource_id,
                };
                if !state.resources.iter().any(|item| item.key == key) {
                    return rejected("not_found", "application resource does not exist");
                }
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if !state.groups[index].resources.contains(&key) {
                    state.groups[index].resources.push(key);
                }
                let group = state.groups[index].clone();
                push_event(&mut state, app_id, Event::GroupChanged(group));
                applied(self.persist(&state))
            }
            Request::UnshareResource {
                group_id,
                resource_id,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                let key = ResourceKey {
                    app_id: app_id.into(),
                    resource_id,
                };
                state.groups[index]
                    .resources
                    .retain(|resource| resource != &key);
                let group = state.groups[index].clone();
                push_event(&mut state, app_id, Event::GroupChanged(group));
                applied(self.persist(&state))
            }

            Request::KvPut {
                resource_id,
                key,
                value,
            } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return response,
                };
                if let Err(error) =
                    append_core_operation(self.resource_path(&resource.key), &key, Some(&value))
                        .await
                {
                    return rejected("storage", &error);
                }
                let mut state = self.state.lock().await;
                state
                    .kv
                    .entry(storage_id(&resource.key))
                    .or_default()
                    .insert(key, value);
                applied(self.persist(&state))
            }
            Request::KvGet { resource_id, key } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return response,
                };
                Response::Value(
                    self.state
                        .lock()
                        .await
                        .kv
                        .get(&storage_id(&resource.key))
                        .and_then(|values| values.get(&key))
                        .cloned(),
                )
            }
            Request::KvDelete { resource_id, key } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return response,
                };
                if let Err(error) =
                    append_core_operation(self.resource_path(&resource.key), &key, None).await
                {
                    return rejected("storage", &error);
                }
                let mut state = self.state.lock().await;
                if let Some(values) = state.kv.get_mut(&storage_id(&resource.key)) {
                    values.remove(&key);
                }
                applied(self.persist(&state))
            }
            Request::LogAppend { resource_id, block } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::AppendOnlyLog])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return response,
                };
                if let Err(error) =
                    append_core_block(self.resource_path(&resource.key), block.clone()).await
                {
                    return rejected("storage", &error);
                }
                let mut state = self.state.lock().await;
                state
                    .logs
                    .entry(storage_id(&resource.key))
                    .or_default()
                    .push(block);
                applied(self.persist(&state))
            }
            Request::LogRead {
                resource_id,
                start,
                limit,
            } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::AppendOnlyLog])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return response,
                };
                let state = self.state.lock().await;
                let blocks =
                    state
                        .logs
                        .get(&storage_id(&resource.key))
                        .map_or_else(Vec::new, |items| {
                            items
                                .iter()
                                .skip(usize::try_from(start).unwrap_or(usize::MAX))
                                .take(limit.min(10_000) as usize)
                                .cloned()
                                .collect()
                        });
                Response::Blocks(blocks)
            }
            Request::FilePut {
                resource_id,
                path,
                bytes,
            } => {
                self.file_operation(app_id, resource_id, FileOperation::Put(path, bytes))
                    .await
            }
            Request::FileGet { resource_id, path } => {
                self.file_operation(app_id, resource_id, FileOperation::Get(path))
                    .await
            }
            Request::FileDelete { resource_id, path } => {
                self.file_operation(app_id, resource_id, FileOperation::Delete(path))
                    .await
            }

            Request::SendMessage {
                target,
                protocol,
                payload,
            } => {
                if !validate_protocol(&protocol) {
                    return rejected("protocol", "invalid application protocol id");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = Self::target_peers(&state, &target);
                let from = state.local_public_key.clone();
                push_event(
                    &mut state,
                    app_id,
                    Event::Message {
                        from,
                        target: target.clone(),
                        protocol: protocol.clone(),
                        payload: payload.clone(),
                    },
                );
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                match self
                    .send_peer_frame(
                        peers,
                        PeerFrame::Message {
                            app_id: app_id.into(),
                            target,
                            protocol,
                            payload,
                        },
                    )
                    .await
                {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("network", &error),
                }
            }
            Request::OpenSession {
                target,
                protocol,
                transport,
                metadata,
            } => {
                if !validate_protocol(&protocol) {
                    return rejected("protocol", "invalid application protocol id");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = Self::target_peers(&state, &target);
                let session = SessionRecord {
                    id: new_id(),
                    owner_app: app_id.into(),
                    target,
                    protocol,
                    transport,
                    status: SessionStatus::Requested,
                    metadata,
                    created_at: unix_millis(),
                };
                state.sessions.push(session.clone());
                push_event(&mut state, app_id, Event::SessionChanged(session.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.session_peers
                    .lock()
                    .await
                    .insert(session.id.clone(), peers.clone());
                if let Err(error) = self
                    .send_peer_frame(
                        peers,
                        PeerFrame::SessionRequest {
                            app_id: app_id.into(),
                            session: session.clone(),
                        },
                    )
                    .await
                {
                    return rejected("network", &error);
                }
                Response::Session(session)
            }
            Request::AcceptSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Open)
                    .await
            }
            Request::RejectSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Rejected)
                    .await
            }
            Request::SessionWrite {
                session_id,
                payload,
            } => {
                self.send_session_payload(app_id, session_id, payload, false)
                    .await
            }
            Request::SessionSendDatagram {
                session_id,
                payload,
            } => {
                if payload.len() > MAX_DATAGRAM {
                    return rejected("datagram_size", "datagram exceeds 65535 bytes");
                }
                self.send_session_payload(app_id, session_id, payload, true)
                    .await
            }
            Request::CloseSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Closed)
                    .await
            }
            Request::RegisterTunnel(registration) => {
                if !validate_resource_id(&registration.id)
                    || registration.display_name.trim().is_empty()
                    || registration.host.trim().is_empty()
                    || registration.port == 0
                {
                    return rejected(
                        "tunnel",
                        "tunnel id, display name, host, and non-zero port are required",
                    );
                }
                let mut state = self.state.lock().await;
                let mut tunnel = TunnelRecord {
                    owner_app: app_id.into(),
                    id: registration.id,
                    display_name: registration.display_name.trim().into(),
                    transport: registration.transport,
                    host: registration.host,
                    port: registration.port,
                    allowed: Vec::new(),
                };
                if let Some(existing) = state
                    .tunnels
                    .iter_mut()
                    .find(|item| item.owner_app == app_id && item.id == tunnel.id)
                {
                    tunnel.allowed.clone_from(&existing.allowed);
                    *existing = tunnel.clone();
                } else {
                    state.tunnels.push(tunnel.clone());
                }
                push_event(&mut state, app_id, Event::TunnelChanged(tunnel.clone()));
                match self.persist(&state) {
                    Ok(()) => Response::Tunnel(tunnel),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::ListTunnels => Response::Tunnels(
                self.state
                    .lock()
                    .await
                    .tunnels
                    .iter()
                    .filter(|tunnel| tunnel.owner_app == app_id)
                    .cloned()
                    .collect(),
            ),
            Request::SetTunnelAccess {
                tunnel_id,
                target,
                allowed,
            } => {
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                if !target.requires_explicit_permission() {
                    return Response::Applied;
                }
                let Some(index) = state
                    .tunnels
                    .iter()
                    .position(|item| item.owner_app == app_id && item.id == tunnel_id)
                else {
                    return rejected("not_found", "application tunnel does not exist");
                };
                if allowed && !state.tunnels[index].allowed.contains(&target) {
                    state.tunnels[index].allowed.push(target);
                } else if !allowed {
                    state.tunnels[index].allowed.retain(|item| item != &target);
                }
                let tunnel = state.tunnels[index].clone();
                push_event(&mut state, app_id, Event::TunnelChanged(tunnel));
                applied(self.persist(&state))
            }
            Request::RemoveTunnel { tunnel_id } => {
                let mut state = self.state.lock().await;
                let old_len = state.tunnels.len();
                state
                    .tunnels
                    .retain(|item| item.owner_app != app_id || item.id != tunnel_id);
                if state.tunnels.len() == old_len {
                    return rejected("not_found", "application tunnel does not exist");
                }
                applied(self.persist(&state))
            }
            Request::OpenTunnel {
                target,
                tunnel_id,
                transport,
            } => {
                if !validate_resource_id(&tunnel_id) {
                    return rejected("tunnel", "invalid remote tunnel id");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = Self::target_peers(&state, &target);
                let session = SessionRecord {
                    id: new_id(),
                    owner_app: app_id.into(),
                    target,
                    protocol: match transport {
                        TunnelTransport::Tcp => "centeral.tunnel.tcp",
                        TunnelTransport::Udp => "centeral.tunnel.udp",
                    }
                    .into(),
                    transport: match transport {
                        TunnelTransport::Tcp => SessionTransport::ReliableStream,
                        TunnelTransport::Udp => SessionTransport::Datagram,
                    },
                    status: SessionStatus::Requested,
                    metadata: BTreeMap::from([("tunnel_id".into(), tunnel_id)]),
                    created_at: unix_millis(),
                };
                state.sessions.push(session.clone());
                push_event(&mut state, app_id, Event::SessionChanged(session.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.session_peers
                    .lock()
                    .await
                    .insert(session.id.clone(), peers.clone());
                if let Err(error) = self
                    .send_peer_frame(
                        peers,
                        PeerFrame::SessionRequest {
                            app_id: app_id.into(),
                            session: session.clone(),
                        },
                    )
                    .await
                {
                    return rejected("network", &error);
                }
                Response::Session(session)
            }

            Request::PollEvents {
                after_sequence,
                limit,
            } => {
                let state = self.state.lock().await;
                Response::Events(events_after(&state, app_id, after_sequence, limit))
            }
            Request::WaitEvents {
                after_sequence,
                limit,
                timeout_ms,
            } => {
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_millis(timeout_ms.min(30_000));
                loop {
                    let events = {
                        let state = self.state.lock().await;
                        events_after(&state, app_id, after_sequence, limit)
                    };
                    if !events.is_empty() || tokio::time::Instant::now() >= deadline {
                        break Response::Events(events);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
            Request::Notify(notification) => {
                if notification.title.trim().is_empty() {
                    return rejected("notification", "notification title cannot be empty");
                }
                let delivered = show_system_notification(app_id, notification.clone()).await;
                let mut state = self.state.lock().await;
                if delivered {
                    push_event(
                        &mut state,
                        app_id,
                        Event::NotificationDelivered {
                            tag: notification.tag,
                        },
                    );
                }
                applied(self.persist(&state))
            }
        }
    }
}

#[derive(Clone)]
pub struct ServiceRuntime {
    port: u16,
    tasks: Arc<Vec<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for ServiceRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceRuntime")
            .field("port", &self.port)
            .finish()
    }
}

impl ServiceRuntime {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        if Arc::strong_count(&self.tasks) == 1 {
            for task in self.tasks.iter() {
                task.abort();
            }
        }
    }
}

pub async fn start(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
) -> Result<ServiceRuntime, String> {
    let public_key =
        crate::account::load_keypair().map(|keypair| crate::account::public_key_hex(&keypair));
    start_with_identity(base_path, network, public_key).await
}

pub async fn start_with_identity(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
) -> Result<ServiceRuntime, String> {
    start_with_identity_at(
        base_path,
        network,
        public_key,
        centeral_sdk::default_endpoint_path(),
    )
    .await
}

pub async fn start_with_identity_at(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
    endpoint_path: impl AsRef<Path>,
) -> Result<ServiceRuntime, String> {
    let mut service = CenteralService::open(base_path)?;
    if let Some(network) = network {
        service = service.with_network(network);
    }
    if let Some(public_key) = public_key {
        service.set_local_public_key(public_key).await?;
    }
    let mut tasks = Vec::new();
    if service.network.is_some() {
        tasks.push(tokio::spawn(service.clone().run_peer_events()));
    }
    let server = Server::bind(endpoint_path.as_ref().to_path_buf(), service)
        .await
        .map_err(|error| error.to_string())?;
    let port = server.port().map_err(|error| error.to_string())?;
    tasks.push(tokio::spawn(async move {
        if let Err(error) = server.run().await {
            tracing::error!("Centeral IPC server stopped: {error}");
        }
    }));
    Ok(ServiceRuntime {
        port,
        tasks: Arc::new(tasks),
    })
}

pub fn load_ui_snapshot(base_path: &Path) -> UiSnapshot {
    let state = load_state(base_path).unwrap_or_default();
    UiSnapshot {
        local_public_key: state.local_public_key,
        connection_policy: state.connection_policy,
        apps: state.apps,
        resources: state.resources,
        people: state.people,
        connection_requests: state.connection_requests,
        groups: state.groups,
        tunnels: state.tunnels,
        devices: state.devices,
    }
}

fn push_event(state: &mut ServiceState, app_id: &str, event: Event) {
    state.next_event_sequence = state.next_event_sequence.saturating_add(1);
    let record = EventRecord {
        sequence: state.next_event_sequence,
        created_at: unix_millis(),
        event,
    };
    let events = state.events.entry(app_id.to_string()).or_default();
    events.push(record);
    if events.len() > MAX_EVENTS_PER_APP {
        events.drain(..events.len() - MAX_EVENTS_PER_APP);
    }
}

fn broadcast_event(state: &mut ServiceState, event: Event) {
    let app_ids: Vec<_> = state.apps.iter().map(|app| app.id.clone()).collect();
    for app_id in app_ids {
        push_event(state, &app_id, event.clone());
    }
}

fn events_after(
    state: &ServiceState,
    app_id: &str,
    after_sequence: u64,
    limit: u32,
) -> Vec<EventRecord> {
    state
        .events
        .get(app_id)
        .into_iter()
        .flatten()
        .filter(|event| event.sequence > after_sequence)
        .take(limit.min(MAX_EVENT_POLL) as usize)
        .cloned()
        .collect()
}

fn upsert_person(
    people: &mut Vec<AccountRecord>,
    public_key: &str,
    status: ConnectionStatus,
) -> AccountRecord {
    if let Some(account) = people
        .iter_mut()
        .find(|account| account.public_key == public_key)
    {
        account.status = status;
        account.connected_at = (status == ConnectionStatus::Connected).then(unix_millis);
        return account.clone();
    }
    let account = AccountRecord {
        public_key: public_key.into(),
        display_name: None,
        status,
        connected_at: (status == ConnectionStatus::Connected).then(unix_millis),
    };
    people.push(account.clone());
    account
}

fn validate_public_key(value: &str) -> Result<(), String> {
    let bytes = hex::decode(value).map_err(|error| format!("public key must be hex: {error}"))?;
    if bytes.len() != 32 {
        return Err("public key must contain exactly 32 bytes".into());
    }
    Ok(())
}

fn storage_id(key: &ResourceKey) -> String {
    let mut hash = Blake2b512::new();
    hash.update((key.app_id.len() as u64).to_be_bytes());
    hash.update(key.app_id.as_bytes());
    hash.update((key.resource_id.len() as u64).to_be_bytes());
    hash.update(key.resource_id.as_bytes());
    hex::encode(&hash.finalize()[..32])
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

async fn create_backend(path: PathBuf, kind: ResourceKind) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start storage worker: {error}"))?;
        runtime.block_on(async move {
            match kind {
                ResourceKind::Hyperdrive | ResourceKind::BlobStore => {
                    let drive = hyperdrive_rs::Hyperdrive::create(path.join("drive"))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(hex::encode(drive.key()))
                }
                ResourceKind::KeyValue | ResourceKind::AppendOnlyLog => {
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

async fn append_core_operation(
    resource_path: PathBuf,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    let block = serde_json::to_vec(&serde_json::json!({
        "key": key,
        "value": value,
        "timestamp": unix_millis(),
    }))
    .map_err(|error| format!("encode KV operation: {error}"))?;
    append_core_block(resource_path, block).await
}

async fn append_core_block(resource_path: PathBuf, block: Vec<u8>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start core worker: {error}"))?;
        runtime.block_on(async move {
            let mut core = centeral_core::log::CoreLog::create(resource_path.join("core"))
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

#[cfg(not(target_os = "android"))]
async fn show_system_notification(app_id: &str, notification: NotificationRequest) -> bool {
    let app_id = app_id.to_string();
    tokio::task::spawn_blocking(move || {
        let urgency = match notification.urgency {
            centeral_sdk::protocol::NotificationUrgency::Low => notify_rust::Urgency::Low,
            centeral_sdk::protocol::NotificationUrgency::Normal => notify_rust::Urgency::Normal,
            centeral_sdk::protocol::NotificationUrgency::Critical => notify_rust::Urgency::Critical,
        };
        notify_rust::Notification::new()
            .appname(&app_id)
            .summary(&notification.title)
            .body(&notification.body)
            .urgency(urgency)
            .show()
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

#[cfg(target_os = "android")]
async fn show_system_notification(_: &str, _: NotificationRequest) -> bool {
    false
}

fn new_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn new_device_id() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

fn format_device_invite_code() -> String {
    let bytes = rand::random::<[u8; 10]>();
    let encoded = hex::encode_upper(bytes);
    format!(
        "CNT-{}-{}-{}-{}-{}",
        &encoded[0..4],
        &encoded[4..8],
        &encoded[8..12],
        &encoded[12..16],
        &encoded[16..20]
    )
}

fn hash_device_invite(code: &str) -> String {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral device invite");
    hash.update(code.as_bytes());
    hex::encode(&hash.finalize()[..32])
}

fn local_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("Centeral on {}", std::env::consts::OS))
}

fn applied(result: Result<(), String>) -> Response {
    match result {
        Ok(()) => Response::Applied,
        Err(error) => rejected("storage", &error),
    }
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
    use centeral_sdk::protocol::{AppRegistration, ResourceRegistration, SessionTransport};

    fn resource(id: &str, kind: ResourceKind) -> ResourceRegistration {
        ResourceRegistration {
            id: id.into(),
            display_name: id.into(),
            kind,
            metadata: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn arbitrary_app_ids_are_isolated_and_never_used_as_paths() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let first_app = "Calendar App / ../../ 日本語";
        let second_app = "com.another.calendar";
        let first = service
            .handle(
                first_app,
                Request::RegisterResource(resource("../config", ResourceKind::KeyValue)),
            )
            .await;
        let second = service
            .handle(
                second_app,
                Request::RegisterResource(resource("../config", ResourceKind::KeyValue)),
            )
            .await;
        let (Response::Resource(first), Response::Resource(second)) = (first, second) else {
            panic!("resource registration failed");
        };
        assert_ne!(first.key, second.key);
        assert_ne!(
            service.resource_path(&first.key),
            service.resource_path(&second.key)
        );
        assert!(service.resource_path(&first.key).starts_with(temp.path()));
    }

    #[tokio::test]
    async fn group_roles_and_app_owned_shares_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "calendar.app",
                Request::RegisterResource(resource("events", ResourceKind::KeyValue)),
            )
            .await;
        let Response::Group(group) = service
            .handle(
                "calendar.app",
                Request::CreateGroup {
                    name: "Family".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        let member = hex::encode([7; 32]);
        assert_eq!(
            service
                .handle(
                    "calendar.app",
                    Request::AddGroupMember {
                        group_id: group.id.clone(),
                        public_key: member,
                        role: GroupRole::Spectator,
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "calendar.app",
                    Request::ShareResource {
                        group_id: group.id.clone(),
                        resource_id: "events".into(),
                    },
                )
                .await,
            Response::Applied
        );
        let Response::Groups(groups) = service.handle("calendar.app", Request::ListGroups).await
        else {
            panic!("group listing failed");
        };
        assert_eq!(groups[0].members[1].role, GroupRole::Spectator);
        assert_eq!(groups[0].resources[0].resource_id, "events");
    }

    #[tokio::test]
    async fn destructive_management_removes_owned_state_and_group_references() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let app_id = "com.example.files";
        assert!(matches!(
            service
                .handle(
                    app_id,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Files".into(),
                        protocols: Vec::new(),
                    }),
                )
                .await,
            Response::App(_)
        ));
        let Response::Resource(resource) = service
            .handle(
                app_id,
                Request::RegisterResource(resource("photos", ResourceKind::Hyperdrive)),
            )
            .await
        else {
            panic!("resource registration failed");
        };
        let Response::Group(group) = service
            .handle(
                app_id,
                Request::CreateGroup {
                    name: "Family".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        assert_eq!(
            service
                .handle(
                    app_id,
                    Request::ShareResource {
                        group_id: group.id.clone(),
                        resource_id: resource.key.resource_id.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        assert!(matches!(
            service
                .handle(
                    app_id,
                    Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                        id: "share".into(),
                        display_name: "File sharing".into(),
                        transport: TunnelTransport::Tcp,
                        host: "127.0.0.1".into(),
                        port: 9000,
                    }),
                )
                .await,
            Response::Tunnel(_)
        ));

        assert_eq!(
            service.handle(app_id, Request::UnregisterApp).await,
            Response::Applied
        );
        let state = service.state.lock().await;
        assert!(state.apps.iter().all(|app| app.id != app_id));
        assert!(state.resources.iter().all(|item| item.key.app_id != app_id));
        assert!(state.tunnels.iter().all(|item| item.owner_app != app_id));
        assert!(state.groups[0].resources.is_empty());
        drop(state);

        assert_eq!(
            service
                .handle(
                    "com.centeral.ui",
                    Request::DeleteGroup { group_id: group.id },
                )
                .await,
            Response::Applied
        );
        assert!(service.state.lock().await.groups.is_empty());
    }

    #[tokio::test]
    async fn mutual_connect_and_open_policy_are_representable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = hex::encode([9; 32]);
        let request_id = service
            .inject_connection_request(&peer, Some("hello".into()))
            .await
            .unwrap();
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::SetConnectionPolicy(ConnectionPolicy::Mutual),
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::Connect {
                        public_key: peer.clone(),
                        message: None,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = service.handle("chat.app", Request::ListPeople).await else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);
        assert!(
            !service
                .state
                .lock()
                .await
                .connection_requests
                .iter()
                .any(|request| request.id == request_id)
        );
    }

    #[tokio::test]
    async fn physical_peer_connections_apply_open_and_mutual_policy() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service.handle_peer_connected([3; 32]).await;
        let Response::ConnectionRequests(requests) = service
            .handle("chat.app", Request::ListConnectionRequests)
            .await
        else {
            panic!("connection request listing failed");
        };
        assert_eq!(requests.len(), 1);
        assert!(requests[0].incoming);
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::RespondToConnection {
                        request_id: requests[0].id.clone(),
                        accept: true,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = service.handle("chat.app", Request::ListPeople).await else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);

        let restricted = CenteralService::open(temp.path().join("restricted")).unwrap();
        restricted
            .handle(
                "chat.app",
                Request::SetConnectionPolicy(ConnectionPolicy::Mutual),
            )
            .await;
        restricted.handle_peer_connected([4; 32]).await;
        let Response::ConnectionRequests(requests) = restricted
            .handle("chat.app", Request::ListConnectionRequests)
            .await
        else {
            panic!("connection request listing failed");
        };
        assert_eq!(requests.len(), 1);
        assert!(requests[0].incoming);
    }

    #[tokio::test]
    async fn devices_are_visible_addressable_and_independently_revocable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "device-aware.app",
                Request::RegisterApp(AppRegistration {
                    display_name: "Device aware".into(),
                    protocols: vec!["device.sync".into()],
                }),
            )
            .await;
        let Response::Devices(initial) = service
            .handle("device-aware.app", Request::ListDevices)
            .await
        else {
            panic!("device listing failed");
        };
        assert_eq!(initial.len(), 1);
        assert!(initial[0].current);

        let Response::DeviceInvite(invite) = service
            .handle(
                "device-aware.app",
                Request::CreateDeviceInvite {
                    expires_in_ms: 60_000,
                },
            )
            .await
        else {
            panic!("device invitation failed");
        };
        let Response::Device(linked) = service
            .handle(
                "device-aware.app",
                Request::JoinDeviceInvite {
                    code: invite.code.clone(),
                    device_name: "Travel laptop".into(),
                    platform: "linux".into(),
                },
            )
            .await
        else {
            panic!("device join failed");
        };
        assert!(!linked.current);
        assert_eq!(
            service
                .handle(
                    "device-aware.app",
                    Request::SendMessage {
                        target: Target::Device {
                            device_id: linked.id.clone(),
                        },
                        protocol: "device.sync".into(),
                        payload: b"wake".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        let Response::Tunnel(tunnel) = service
            .handle(
                "device-aware.app",
                Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                    id: "ssh".into(),
                    display_name: "SSH".into(),
                    transport: TunnelTransport::Tcp,
                    host: "127.0.0.1".into(),
                    port: 22,
                }),
            )
            .await
        else {
            panic!("tunnel registration failed");
        };
        assert_eq!(
            service
                .handle(
                    "device-aware.app",
                    Request::SetTunnelAccess {
                        tunnel_id: tunnel.id,
                        target: Target::device(linked.id.clone()),
                        allowed: false,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::Tunnels(tunnels) = service
            .handle("device-aware.app", Request::ListTunnels)
            .await
        else {
            panic!("tunnel listing failed");
        };
        assert!(tunnels[0].allowed.is_empty());
        assert!(matches!(
            service
                .handle(
                    "device-aware.app",
                    Request::JoinDeviceInvite {
                        code: invite.code,
                        device_name: "Replay".into(),
                        platform: "linux".into(),
                    },
                )
                .await,
            Response::Error { .. }
        ));
        assert_eq!(
            service
                .handle(
                    "device-aware.app",
                    Request::RevokeDevice {
                        device_id: linked.id.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        assert!(matches!(
            service
                .handle(
                    "device-aware.app",
                    Request::OpenSession {
                        target: Target::Device {
                            device_id: linked.id,
                        },
                        protocol: "device.sync".into(),
                        transport: SessionTransport::ReliableStream,
                        metadata: BTreeMap::new(),
                    },
                )
                .await,
            Response::Error { .. }
        ));
    }

    #[tokio::test]
    async fn generic_streams_and_datagrams_cover_ssh_and_call_transports() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let Response::Group(group) = service
            .handle(
                "communications.app",
                Request::CreateGroup {
                    name: "Team".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        for (protocol, transport) in [
            ("ssh", SessionTransport::ReliableStream),
            ("voice.opus", SessionTransport::Datagram),
        ] {
            let Response::Session(session) = service
                .handle(
                    "communications.app",
                    Request::OpenSession {
                        target: Target::Group {
                            group_id: group.id.clone(),
                        },
                        protocol: protocol.into(),
                        transport,
                        metadata: BTreeMap::new(),
                    },
                )
                .await
            else {
                panic!("session opening failed");
            };
            assert_eq!(
                service
                    .handle(
                        "communications.app",
                        Request::AcceptSession {
                            session_id: session.id.clone(),
                        },
                    )
                    .await,
                Response::Applied
            );
            let request = match transport {
                SessionTransport::ReliableStream => Request::SessionWrite {
                    session_id: session.id,
                    payload: b"transport bytes".to_vec(),
                },
                SessionTransport::Datagram => Request::SessionSendDatagram {
                    session_id: session.id,
                    payload: b"packet".to_vec(),
                },
            };
            assert_eq!(
                service.handle("communications.app", request).await,
                Response::Applied
            );
        }
    }

    #[tokio::test]
    async fn append_log_and_hyperdrive_cover_chat_and_folder_sync() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "collaboration.app",
                Request::RegisterApp(AppRegistration {
                    display_name: "Collaboration".into(),
                    protocols: vec!["chat".into()],
                }),
            )
            .await;
        service
            .handle(
                "collaboration.app",
                Request::RegisterResource(resource("chat", ResourceKind::AppendOnlyLog)),
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::LogAppend {
                        resource_id: "chat".into(),
                        block: b"hello".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        service
            .handle(
                "collaboration.app",
                Request::RegisterResource(resource("folder", ResourceKind::Hyperdrive)),
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FilePut {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                        bytes: b"persistent".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileGet {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                    },
                )
                .await,
            Response::Value(Some(b"persistent".to_vec()))
        );
    }

    #[tokio::test]
    async fn public_sdk_composes_resources_groups_sessions_tunnels_and_events() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());

        let client = centeral_sdk::Client::connect_to("Any app id / 日本語", &endpoint)
            .await
            .unwrap();
        client
            .register_app(
                "Everything app",
                vec!["chat".into(), "remote.desktop".into()],
            )
            .await
            .unwrap();
        client
            .register_resource(
                "calendar/config",
                "Calendar",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let devices = client.devices().await.unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].current);
        let invite = client
            .create_device_invite(std::time::Duration::from_secs(60))
            .await
            .unwrap();
        let tablet = client
            .join_device(invite.code, "Tablet", "android")
            .await
            .unwrap();
        assert!(!tablet.current);
        assert_eq!(client.devices().await.unwrap().len(), 2);
        let group = client.create_group("Friends").await.unwrap();
        client
            .share_resource(&group.id, "calendar/config")
            .await
            .unwrap();

        let session = client
            .open_session(
                Target::Group {
                    group_id: group.id.clone(),
                },
                "voice.opus",
                SessionTransport::Datagram,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        client.accept_session(&session.id).await.unwrap();
        client
            .session_send_datagram(&session.id, b"audio packet".to_vec())
            .await
            .unwrap();

        client
            .register_tunnel(
                "ssh/devbox",
                "Development SSH",
                TunnelTransport::Tcp,
                "127.0.0.1",
                22,
            )
            .await
            .unwrap();
        client
            .set_tunnel_access("ssh/devbox", Target::Group { group_id: group.id }, true)
            .await
            .unwrap();
        assert_eq!(client.tunnels().await.unwrap().len(), 1);

        let event_client = client.event_client().await.unwrap();
        let events = event_client
            .wait_events(0, 100, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event.event, Event::SessionDatagram { .. }))
        );
        task.abort();
    }
}
