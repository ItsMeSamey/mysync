//! Authenticated local provider used by applications through `centeral-sdk`.

use async_trait::async_trait;
use blake2::{Blake2b512, Digest};
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionPolicy, ConnectionRequestRecord, ConnectionStatus,
    DeviceInvite, DevicePairingRequestRecord, DeviceRecord, Event, EventRecord, FileEntry,
    GroupMember, GroupRecord, GroupRole, LocalForwardRecord, NotificationRequest, Request,
    ResourceKey, ResourceKind, ResourceRecord, Response, SessionRecord, SessionStatus,
    SessionTransport, Target, TunnelRecord, TunnelTransport, validate_protocol,
    validate_resource_id,
};
use centeral_sdk::{Handler, Server};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, watch};

use crate::backend::{BackendWorker, FileOperation, FileResult};

const MAX_EVENTS_PER_APP: usize = 1_000;
const MAX_EVENT_POLL: u32 = 1_000;
const MAX_DATAGRAM: usize = u16::MAX as usize;
const MAX_DEVICE_INVITE_LIFETIME_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Clone, Serialize, Deserialize)]
struct StoredDeviceInvite {
    code_hash: String,
    expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredDevicePairingRequest {
    id: String,
    device_name: String,
    platform: String,
    requested_at: u64,
    expires_at: u64,
    code_hash: String,
}

impl StoredDevicePairingRequest {
    fn public(&self) -> DevicePairingRequestRecord {
        DevicePairingRequestRecord {
            id: self.id.clone(),
            device_name: self.device_name.clone(),
            platform: self.platform.clone(),
            requested_at: self.requested_at,
            expires_at: self.expires_at,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum PeerFrame {
    AccountHello {
        account_public_key: String,
        device_id: String,
        device_name: String,
        platform: String,
        signature: String,
    },
    ConnectionRequest {
        message: Option<String>,
    },
    ConnectionDecision {
        accepted: bool,
    },
    Disconnect,
    GroupSync {
        group: GroupRecord,
    },
    GroupDelete {
        group_id: String,
    },
    DeviceSync {
        devices: Vec<DeviceRecord>,
    },
    AccountStateSync {
        connection_policy: ConnectionPolicy,
        apps: Vec<AppRecord>,
        resources: Vec<ResourceRecord>,
        people: Vec<AccountRecord>,
        connection_requests: Vec<ConnectionRequestRecord>,
        tunnels: Vec<TunnelRecord>,
    },
    ResourceMutation {
        group_id: String,
        resource: ResourceRecord,
        mutation_id: String,
        mutation: ResourceMutation,
    },
    DevicePairRequest {
        code: String,
        device_name: String,
        platform: String,
    },
    DevicePairApproved {
        seed: Vec<u8>,
        devices: Vec<DeviceRecord>,
    },
    DevicePairDenied {
        reason: String,
    },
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResourceMutation {
    CoreBlock { block: Vec<u8> },
    FilePut { path: String, bytes: Vec<u8> },
    FileDelete { path: String },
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
    device_pairing_requests: Vec<StoredDevicePairingRequest>,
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
    #[serde(default)]
    seen_mutations: Vec<String>,
    #[serde(default)]
    file_tombstones: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    file_revisions: BTreeMap<String, BTreeMap<String, String>>,
}

fn default_connection_policy() -> ConnectionPolicy {
    ConnectionPolicy::Open
}

fn account_hello_bytes(
    account_public_key: &str,
    device_id: &str,
    device_name: &str,
    platform: &str,
) -> Vec<u8> {
    format!(
        "centeral-account-device-alpha\0{account_public_key}\0{device_id}\0{device_name}\0{platform}"
    )
    .into_bytes()
}

fn verify_account_hello(
    peer: [u8; 32],
    account_public_key: &str,
    device_id: &str,
    device_name: &str,
    platform: &str,
    signature: &str,
) -> bool {
    if device_id != hex::encode(peer) {
        return false;
    }
    let Ok(public): Result<[u8; 32], _> = hex::decode(account_public_key).and_then(|bytes| {
        bytes
            .try_into()
            .map_err(|_| hex::FromHexError::InvalidStringLength)
    }) else {
        return false;
    };
    let Ok(signature): Result<[u8; 64], _> = hex::decode(signature).and_then(|bytes| {
        bytes
            .try_into()
            .map_err(|_| hex::FromHexError::InvalidStringLength)
    }) else {
        return false;
    };
    VerifyingKey::from_bytes(&public).is_ok_and(|key| {
        key.verify(
            &account_hello_bytes(account_public_key, device_id, device_name, platform),
            &Signature::from_bytes(&signature),
        )
        .is_ok()
    })
}

type TunnelInput = tokio::sync::mpsc::Sender<(Vec<u8>, bool)>;

struct LocalForwardTask {
    session_id: String,
    app_id: String,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone)]
pub struct CenteralService {
    base_path: PathBuf,
    state: Arc<Mutex<ServiceState>>,
    backends: BackendWorker,
    network: Option<Arc<crate::net::Swarm>>,
    pairing_seed: Option<[u8; 32]>,
    session_peers: Arc<Mutex<HashMap<String, Vec<[u8; 32]>>>>,
    tunnel_inputs: Arc<Mutex<HashMap<String, TunnelInput>>>,
    tunnel_status: Arc<Mutex<HashMap<String, watch::Sender<SessionStatus>>>>,
    local_forwards: Arc<Mutex<HashMap<String, LocalForwardTask>>>,
    peer_accounts: Arc<std::sync::RwLock<HashMap<[u8; 32], String>>>,
    event_notify: Arc<Notify>,
    state_key: Option<[u8; 32]>,
}

#[derive(Clone, Default, Serialize)]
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
    pub device_pairing_requests: Vec<DevicePairingRequestRecord>,
}

impl CenteralService {
    pub fn open(base_path: PathBuf) -> Result<Self, String> {
        Self::open_with_state_key(base_path, None)
    }

    fn open_with_state_key(
        base_path: PathBuf,
        state_key: Option<[u8; 32]>,
    ) -> Result<Self, String> {
        let mut state = load_state(&base_path, state_key.as_ref())?;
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
        persist_state(&base_path, &state, state_key.as_ref())?;
        Ok(Self {
            base_path,
            state: Arc::new(Mutex::new(state)),
            backends: BackendWorker::start()?,
            network: None,
            pairing_seed: None,
            session_peers: Arc::new(Mutex::new(HashMap::new())),
            tunnel_inputs: Arc::new(Mutex::new(HashMap::new())),
            tunnel_status: Arc::new(Mutex::new(HashMap::new())),
            local_forwards: Arc::new(Mutex::new(HashMap::new())),
            peer_accounts: Arc::new(std::sync::RwLock::new(HashMap::new())),
            event_notify: Arc::new(Notify::new()),
            state_key,
        })
    }

    pub fn with_network(mut self, network: Arc<crate::net::Swarm>) -> Self {
        self.network = Some(network);
        self
    }

    pub fn with_pairing_seed(mut self, seed: Option<[u8; 32]>) -> Self {
        self.pairing_seed = seed;
        self
    }

    async fn set_current_device_identity(&self, device_id: String) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if state.current_device_id == device_id {
            return Ok(());
        }
        let old_id = state.current_device_id.clone();
        if let Some(device) = state.devices.iter_mut().find(|device| device.id == old_id) {
            device.id = device_id.clone();
        }
        state.current_device_id = device_id.clone();
        for device in &mut state.devices {
            device.current = device.id == device_id;
        }
        self.persist(&state)
    }

    async fn run_peer_events(self) {
        let Some(network) = &self.network else {
            return;
        };
        while let Some(incoming) = network.receive().await {
            match incoming {
                crate::net::NetworkEvent::Connected { peer } => {
                    self.handle_peer_connected(peer).await;
                }
                crate::net::NetworkEvent::Disconnected { peer } => {
                    self.handle_peer_disconnected(peer).await;
                }
                crate::net::NetworkEvent::Frame { peer, bytes } => {
                    match serde_json::from_slice(&bytes) {
                        Ok(frame) => self.handle_peer_frame(peer, frame).await,
                        Err(error) => tracing::debug!(
                            peer = %hex::encode(peer),
                            %error,
                            "ignored invalid peer frame"
                        ),
                    }
                }
            }
        }
    }

    async fn handle_peer_frame(&self, peer: [u8; 32], frame: PeerFrame) {
        match &frame {
            PeerFrame::AccountHello {
                account_public_key,
                device_id,
                device_name,
                platform,
                signature,
            } => {
                if verify_account_hello(
                    peer,
                    account_public_key,
                    device_id,
                    device_name,
                    platform,
                    signature,
                ) {
                    if let Ok(mut accounts) = self.peer_accounts.write() {
                        accounts.insert(peer, account_public_key.clone());
                    }
                    let trusted = {
                        let mut state = self.state.lock().await;
                        let same_account = account_public_key == &state.local_public_key;
                        let mut changed = None;
                        let own_device = if same_account {
                            if let Some(device) = state
                                .devices
                                .iter_mut()
                                .find(|device| device.id == *device_id)
                            {
                                if !device.revoked {
                                    device.last_seen_at = unix_millis();
                                    if !device_name.trim().is_empty() {
                                        device.name = device_name.trim().into();
                                    }
                                    if !platform.trim().is_empty() {
                                        device.platform = platform.trim().into();
                                    }
                                    changed = Some(device.clone());
                                    true
                                } else {
                                    false
                                }
                            } else {
                                let now = unix_millis();
                                let device = DeviceRecord {
                                    id: device_id.clone(),
                                    name: fallback_name(device_name, "Recovered device"),
                                    platform: fallback_name(platform, "Unknown"),
                                    added_at: now,
                                    last_seen_at: now,
                                    current: false,
                                    revoked: false,
                                };
                                state.devices.push(device.clone());
                                changed = Some(device);
                                true
                            }
                        } else {
                            false
                        };
                        if let Some(device) = changed {
                            broadcast_event(&mut state, Event::DeviceChanged(device));
                            let _ = self.persist(&state);
                        }
                        own_device
                            || state.people.iter().any(|person| {
                                person.public_key == *account_public_key
                                    && person.status == ConnectionStatus::Connected
                            })
                    };
                    if trusted {
                        self.sync_peer(peer).await;
                    }
                }
                return;
            }
            PeerFrame::ConnectionRequest { message } => {
                self.handle_connection_request(peer, message.clone()).await;
                return;
            }
            PeerFrame::ConnectionDecision { accepted } => {
                self.handle_connection_decision(peer, *accepted).await;
                return;
            }
            PeerFrame::Disconnect => {
                self.handle_peer_disconnected(peer).await;
                if let Some(network) = &self.network {
                    network.disconnect(peer);
                }
                return;
            }
            PeerFrame::GroupSync { group } => {
                self.apply_group_sync(peer, group.clone()).await;
                return;
            }
            PeerFrame::GroupDelete { group_id } => {
                self.apply_group_delete(peer, group_id).await;
                return;
            }
            PeerFrame::DeviceSync { devices } => {
                self.apply_device_sync(peer, devices.clone()).await;
                return;
            }
            PeerFrame::AccountStateSync {
                connection_policy,
                apps,
                resources,
                people,
                connection_requests,
                tunnels,
            } => {
                self.apply_account_state_sync(
                    peer,
                    *connection_policy,
                    apps.clone(),
                    resources.clone(),
                    people.clone(),
                    connection_requests.clone(),
                    tunnels.clone(),
                )
                .await;
                return;
            }
            PeerFrame::ResourceMutation {
                group_id,
                resource,
                mutation_id,
                mutation,
            } => {
                self.apply_resource_mutation(
                    peer,
                    group_id,
                    resource.clone(),
                    mutation_id,
                    mutation.clone(),
                )
                .await;
                return;
            }
            _ => {}
        }
        if let PeerFrame::DevicePairRequest {
            code,
            device_name,
            platform,
        } = &frame
        {
            tracing::debug!(peer = %hex::encode(peer), "received device pairing request frame");
            self.handle_device_pair_request(peer, code, device_name, platform)
                .await;
            return;
        }
        if matches!(
            frame,
            PeerFrame::DevicePairApproved { .. } | PeerFrame::DevicePairDenied { .. }
        ) {
            return;
        }
        if let PeerFrame::SessionRequest { session, .. } = &frame
            && session.protocol.starts_with("centeral.tunnel.")
        {
            self.handle_tunnel_request(peer, session.clone()).await;
            return;
        }
        if let PeerFrame::SessionPayload {
            session_id,
            payload,
            datagram,
            ..
        } = &frame
            && let Some(input) = self.tunnel_inputs.lock().await.get(session_id).cloned()
        {
            let _ = input.send((payload.clone(), *datagram)).await;
            return;
        }
        if let PeerFrame::SessionState {
            session_id, status, ..
        } = &frame
            && let Some(sender) = self.tunnel_status.lock().await.get(session_id).cloned()
        {
            let _ = sender.send(*status);
        }
        if let PeerFrame::SessionState {
            session_id,
            status: SessionStatus::Closed | SessionStatus::Rejected,
            ..
        } = &frame
        {
            self.tunnel_inputs.lock().await.remove(session_id);
        }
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
                        from: self.peer_account_id(peer),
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
            PeerFrame::DevicePairRequest { .. }
            | PeerFrame::DevicePairApproved { .. }
            | PeerFrame::DevicePairDenied { .. } => return,
            PeerFrame::AccountHello { .. }
            | PeerFrame::ConnectionRequest { .. }
            | PeerFrame::ConnectionDecision { .. }
            | PeerFrame::Disconnect
            | PeerFrame::GroupSync { .. }
            | PeerFrame::GroupDelete { .. }
            | PeerFrame::DeviceSync { .. }
            | PeerFrame::AccountStateSync { .. }
            | PeerFrame::ResourceMutation { .. } => return,
        }
        if let Err(error) = self.persist(&state) {
            tracing::warn!("persist incoming peer event: {error}");
        }
    }

    async fn handle_device_pair_request(
        &self,
        peer: [u8; 32],
        code: &str,
        device_name: &str,
        platform: &str,
    ) {
        if self.pairing_seed.is_none() {
            return;
        }
        let now = unix_millis();
        let mut state = self.state.lock().await;
        let Some(invite) = state
            .device_invites
            .iter()
            .find(|invite| invite.expires_at > now && invite.code_hash == hash_device_invite(code))
        else {
            return;
        };
        let id = hex::encode(peer);
        let expires_at = invite.expires_at;
        let code_hash = invite.code_hash.clone();
        state
            .device_pairing_requests
            .retain(|request| request.expires_at > now && request.id != id);
        state
            .device_pairing_requests
            .push(StoredDevicePairingRequest {
                id,
                device_name: fallback_name(device_name, "Device"),
                platform: fallback_name(platform, "Android"),
                requested_at: now,
                expires_at,
                code_hash,
            });
        if let Err(error) = self.persist(&state) {
            tracing::warn!(%error, "failed to persist device pairing request");
            return;
        }
        self.event_notify.notify_waiters();
    }

    async fn open_local_tcp_forward(
        &self,
        app_id: &str,
        target: Target,
        tunnel_id: String,
    ) -> Response {
        if !validate_resource_id(&tunnel_id) {
            return rejected("tunnel", "invalid remote tunnel id");
        }
        let listener = match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await
        {
            Ok(listener) => listener,
            Err(error) => return rejected("network", &format!("bind loopback forward: {error}")),
        };
        let port = match listener.local_addr() {
            Ok(address) => address.port(),
            Err(error) => {
                return rejected("network", &format!("inspect loopback forward: {error}"));
            }
        };
        let (session, peers) = {
            let mut state = self.state.lock().await;
            if let Err(response) = Self::validate_target(&state, &target) {
                return *response;
            }
            let peers = Self::target_peers(&state, &target);
            if peers.len() != 1 {
                return rejected(
                    "target",
                    "a local TCP forward must target one account or device, not an entire group",
                );
            }
            let session = SessionRecord {
                id: new_id(),
                owner_app: app_id.into(),
                target: target.clone(),
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata: BTreeMap::from([("tunnel_id".into(), tunnel_id.clone())]),
                created_at: unix_millis(),
            };
            state.sessions.push(session.clone());
            push_event(&mut state, app_id, Event::SessionChanged(session.clone()));
            if let Err(error) = self.persist(&state) {
                return rejected("storage", &error);
            }
            (session, peers)
        };

        let forward_id = new_id();
        let peer = peers[0];
        let (input, mut incoming) = tokio::sync::mpsc::channel::<(Vec<u8>, bool)>(256);
        let (status_tx, mut status_rx) = watch::channel(SessionStatus::Requested);
        self.tunnel_inputs
            .lock()
            .await
            .insert(session.id.clone(), input);
        self.tunnel_status
            .lock()
            .await
            .insert(session.id.clone(), status_tx);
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
            self.tunnel_inputs.lock().await.remove(&session.id);
            self.tunnel_status.lock().await.remove(&session.id);
            self.session_peers.lock().await.remove(&session.id);
            return rejected("network", &error);
        }

        let inputs = self.tunnel_inputs.clone();
        let statuses = self.tunnel_status.clone();
        let session_peers = self.session_peers.clone();
        let forwards = self.local_forwards.clone();
        let network = self.network.clone();
        let task_session_id = session.id.clone();
        let task_forward_id = forward_id.clone();
        let task_app_id = app_id.to_string();
        let task = tokio::spawn(async move {
            let relay = async {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        match *status_rx.borrow() {
                            SessionStatus::Open => return Ok(()),
                            SessionStatus::Rejected | SessionStatus::Closed => {
                                return Err("remote tunnel was rejected".to_string());
                            }
                            SessionStatus::Requested => {}
                        }
                        status_rx.changed().await.map_err(|_| "remote tunnel closed".to_string())?;
                    }
                })
                .await
                .map_err(|_| "remote tunnel timed out".to_string())??;
                let (mut socket, _) = tokio::time::timeout(
                    std::time::Duration::from_secs(120),
                    listener.accept(),
                )
                .await
                .map_err(|_| "local client did not connect".to_string())?
                .map_err(|error| error.to_string())?;
                let mut buffer = vec![0; 64 * 1024];
                loop {
                    tokio::select! {
                        input = incoming.recv() => {
                            let Some((payload, false)) = input else { break };
                            use tokio::io::AsyncWriteExt;
                            socket.write_all(&payload).await.map_err(|error| error.to_string())?;
                        }
                        read = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer) => {
                            let length = read.map_err(|error| error.to_string())?;
                            if length == 0 { break; }
                            send_network_frame(&network, peer, &PeerFrame::SessionPayload {
                                app_id: task_app_id.clone(),
                                session_id: task_session_id.clone(),
                                payload: buffer[..length].to_vec(),
                                datagram: false,
                            }).await?;
                        }
                        changed = status_rx.changed() => {
                            if changed.is_err() || matches!(*status_rx.borrow(), SessionStatus::Rejected | SessionStatus::Closed) {
                                break;
                            }
                        }
                    }
                }
                Ok::<(), String>(())
            }
            .await;
            inputs.lock().await.remove(&task_session_id);
            statuses.lock().await.remove(&task_session_id);
            session_peers.lock().await.remove(&task_session_id);
            forwards.lock().await.remove(&task_forward_id);
            let _ = send_network_frame(
                &network,
                peer,
                &PeerFrame::SessionState {
                    app_id: task_app_id,
                    session_id: task_session_id,
                    status: if relay.is_ok() {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Rejected
                    },
                },
            )
            .await;
        });
        self.local_forwards.lock().await.insert(
            forward_id.clone(),
            LocalForwardTask {
                session_id: session.id.clone(),
                app_id: app_id.to_string(),
                abort: task.abort_handle(),
            },
        );
        Response::LocalForward(LocalForwardRecord {
            id: forward_id,
            session_id: session.id,
            target,
            tunnel_id,
            host: std::net::Ipv4Addr::LOCALHOST.to_string(),
            port,
        })
    }

    async fn close_local_forward(&self, forward_id: &str) -> Response {
        let Some(task) = self.local_forwards.lock().await.remove(forward_id) else {
            return rejected("not_found", "local forward does not exist");
        };
        task.abort.abort();
        self.tunnel_inputs.lock().await.remove(&task.session_id);
        self.tunnel_status.lock().await.remove(&task.session_id);
        let peers = self
            .session_peers
            .lock()
            .await
            .remove(&task.session_id)
            .unwrap_or_default();
        let _ = self
            .send_peer_frame(
                peers,
                PeerFrame::SessionState {
                    app_id: task.app_id,
                    session_id: task.session_id,
                    status: SessionStatus::Closed,
                },
            )
            .await;
        Response::Applied
    }

    async fn handle_tunnel_request(&self, peer: [u8; 32], mut session: SessionRecord) {
        let Some(tunnel_id) = session.metadata.get("tunnel_id").cloned() else {
            return;
        };
        let peer_account = self.peer_account_id(peer);
        let peer_device = hex::encode(peer);
        let (tunnel, authorized) = {
            let state = self.state.lock().await;
            let expected = if session.transport == SessionTransport::Datagram {
                TunnelTransport::Udp
            } else {
                TunnelTransport::Tcp
            };
            let tunnel = state
                .tunnels
                .iter()
                .find(|tunnel| {
                    tunnel.owner_app == session.owner_app
                        && tunnel.id == tunnel_id
                        && tunnel.transport == expected
                })
                .cloned();
            let authorized = tunnel.as_ref().is_some_and(|tunnel| {
                tunnel.allowed.iter().any(|target| match target {
                    Target::Account { public_key } => public_key == &peer_account,
                    Target::Device { device_id } => device_id == &peer_device,
                    Target::Group { group_id } => state.groups.iter().any(|group| {
                        group.id == *group_id
                            && group
                                .members
                                .iter()
                                .any(|member| member.public_key == peer_account)
                    }),
                }) || state
                    .devices
                    .iter()
                    .any(|device| device.id == peer_device && !device.revoked)
            });
            (tunnel, authorized)
        };
        let Some(tunnel) = tunnel.filter(|_| authorized) else {
            let _ = self
                .send_peer_frame(
                    vec![peer],
                    PeerFrame::SessionState {
                        app_id: session.owner_app.clone(),
                        session_id: session.id.clone(),
                        status: SessionStatus::Rejected,
                    },
                )
                .await;
            return;
        };
        let transport = match tunnel.transport {
            TunnelTransport::Tcp => centeral_core::tunnel::Transport::Tcp,
            TunnelTransport::Udp => centeral_core::tunnel::Transport::Udp,
        };
        let Ok(request) = centeral_core::tunnel::TunnelRequest::new(
            tunnel.id,
            transport,
            tunnel.host,
            tunnel.port,
        ) else {
            return;
        };
        session.status = SessionStatus::Open;
        let (input, mut incoming) = tokio::sync::mpsc::channel::<(Vec<u8>, bool)>(256);
        self.tunnel_inputs
            .lock()
            .await
            .insert(session.id.clone(), input);
        self.session_peers
            .lock()
            .await
            .insert(session.id.clone(), vec![peer]);
        let network = self.network.clone();
        let inputs = self.tunnel_inputs.clone();
        let session_id = session.id.clone();
        let app_id = session.owner_app.clone();
        tokio::spawn(async move {
            let result = match request.transport {
                centeral_core::tunnel::Transport::Tcp => async {
                    let mut socket = tokio::net::TcpStream::connect((request.host.as_str(), request.port))
                        .await
                        .map_err(|error| error.to_string())?;
                    let mut buffer = vec![0; 64 * 1024];
                    loop {
                        tokio::select! {
                            input = incoming.recv() => {
                                let Some((payload, false)) = input else { break };
                                use tokio::io::AsyncWriteExt;
                                socket.write_all(&payload).await.map_err(|error| error.to_string())?;
                            }
                            read = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer) => {
                                let length = read.map_err(|error| error.to_string())?;
                                if length == 0 { break; }
                                send_network_frame(&network, peer, &PeerFrame::SessionPayload {
                                    app_id: app_id.clone(), session_id: session_id.clone(),
                                    payload: buffer[..length].to_vec(), datagram: false,
                                }).await?;
                            }
                        }
                    }
                    Ok::<(), String>(())
                }.await,
                centeral_core::tunnel::Transport::Udp => async {
                    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.map_err(|error| error.to_string())?;
                    socket.connect((request.host.as_str(), request.port)).await.map_err(|error| error.to_string())?;
                    let mut buffer = vec![0; u16::MAX as usize];
                    loop {
                        tokio::select! {
                            input = incoming.recv() => {
                                let Some((payload, true)) = input else { break };
                                socket.send(&payload).await.map_err(|error| error.to_string())?;
                            }
                            read = socket.recv(&mut buffer) => {
                                let length = read.map_err(|error| error.to_string())?;
                                send_network_frame(&network, peer, &PeerFrame::SessionPayload {
                                    app_id: app_id.clone(), session_id: session_id.clone(),
                                    payload: buffer[..length].to_vec(), datagram: true,
                                }).await?;
                            }
                        }
                    }
                    Ok::<(), String>(())
                }.await,
            };
            inputs.lock().await.remove(&session_id);
            let status = if result.is_ok() {
                SessionStatus::Closed
            } else {
                SessionStatus::Rejected
            };
            let _ = send_network_frame(
                &network,
                peer,
                &PeerFrame::SessionState {
                    app_id,
                    session_id,
                    status,
                },
            )
            .await;
        });
        let _ = self
            .send_peer_frame(
                vec![peer],
                PeerFrame::SessionState {
                    app_id: session.owner_app,
                    session_id: session.id,
                    status: SessionStatus::Open,
                },
            )
            .await;
    }

    fn app_accepts_protocol(state: &ServiceState, app_id: &str, protocol: &str) -> bool {
        state
            .apps
            .iter()
            .any(|app| app.id == app_id && app.protocols.iter().any(|item| item == protocol))
    }

    fn peer_account_id(&self, peer: [u8; 32]) -> String {
        self.peer_accounts
            .read()
            .ok()
            .and_then(|accounts| accounts.get(&peer).cloned())
            .unwrap_or_else(|| hex::encode(peer))
    }

    async fn handle_peer_connected(&self, peer: [u8; 32]) {
        if let (Some(network), Some(seed)) = (&self.network, self.pairing_seed) {
            let (account_public_key, device_id, device_name, platform) = {
                let state = self.state.lock().await;
                let current = state
                    .devices
                    .iter()
                    .find(|device| device.id == state.current_device_id);
                (
                    state.local_public_key.clone(),
                    state.current_device_id.clone(),
                    current
                        .map(|device| device.name.clone())
                        .unwrap_or_else(local_device_name),
                    current
                        .map(|device| device.platform.clone())
                        .unwrap_or_else(|| std::env::consts::OS.into()),
                )
            };
            let signature = SigningKey::from_bytes(&seed)
                .sign(&account_hello_bytes(
                    &account_public_key,
                    &device_id,
                    &device_name,
                    &platform,
                ))
                .to_bytes();
            if let Ok(bytes) = serde_json::to_vec(&PeerFrame::AccountHello {
                account_public_key,
                device_id,
                device_name,
                platform,
                signature: hex::encode(signature),
            }) {
                let _ = network.send(peer, bytes).await;
            }
        }
        let public_key = hex::encode(peer);
        let (outgoing, trusted) = {
            let state = self.state.lock().await;
            (
                state
                    .connection_requests
                    .iter()
                    .find(|request| request.public_key == public_key && !request.incoming)
                    .map(|request| request.message.clone()),
                state
                    .devices
                    .iter()
                    .any(|device| device.id == public_key && !device.revoked)
                    || state.people.iter().any(|person| {
                        person.public_key == public_key
                            && person.status == ConnectionStatus::Connected
                    }),
            )
        };
        if let (Some(network), Some(message)) = (&self.network, outgoing)
            && let Ok(bytes) = serde_json::to_vec(&PeerFrame::ConnectionRequest { message })
        {
            let _ = network.send(peer, bytes).await;
        }
        if trusted {
            self.sync_peer(peer).await;
        }
    }

    async fn handle_connection_request(&self, peer: [u8; 32], message: Option<String>) {
        let public_key = hex::encode(peer);
        let mut state = self.state.lock().await;
        if state.people.iter().any(|person| {
            person.public_key == public_key && person.status == ConnectionStatus::Connected
        }) {
            return;
        }
        let outgoing = state
            .connection_requests
            .iter()
            .position(|request| request.public_key == public_key && !request.incoming);
        if state.connection_policy == ConnectionPolicy::Mutual && outgoing.is_some() {
            state
                .connection_requests
                .retain(|request| request.public_key != public_key);
            let account =
                upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
            broadcast_event(&mut state, Event::ConnectionChanged(account));
            let _ = self.persist(&state);
            drop(state);
            let _ = self
                .send_peer_frame(vec![peer], PeerFrame::ConnectionDecision { accepted: true })
                .await;
            self.sync_peer(peer).await;
            return;
        }
        if !state
            .connection_requests
            .iter()
            .any(|request| request.public_key == public_key && request.incoming)
        {
            let request = ConnectionRequestRecord {
                id: new_id(),
                public_key,
                incoming: true,
                message,
                created_at: unix_millis(),
            };
            state.connection_requests.push(request.clone());
            broadcast_event(&mut state, Event::ConnectionRequest(request));
        }
        let _ = self.persist(&state);
    }

    async fn handle_connection_decision(&self, peer: [u8; 32], accepted: bool) {
        let public_key = hex::encode(peer);
        let mut state = self.state.lock().await;
        state
            .connection_requests
            .retain(|request| request.public_key != public_key);
        if accepted {
            let account =
                upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
            broadcast_event(&mut state, Event::ConnectionChanged(account));
        }
        let _ = self.persist(&state);
        drop(state);
        if accepted {
            self.sync_peer(peer).await;
        }
    }

    async fn handle_peer_disconnected(&self, peer: [u8; 32]) {
        let public_key = self.peer_account_id(peer);
        if let Ok(mut accounts) = self.peer_accounts.write() {
            accounts.remove(&peer);
        }
        let mut state = self.state.lock().await;
        if let Some(person) = state
            .people
            .iter_mut()
            .find(|person| person.public_key == public_key)
        {
            person.status = ConnectionStatus::PendingOutgoing;
            person.connected_at = None;
            let changed = person.clone();
            broadcast_event(&mut state, Event::ConnectionChanged(changed));
            let _ = self.persist(&state);
        }
    }

    async fn apply_group_sync(&self, peer: [u8; 32], group: GroupRecord) {
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        let own_device = state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked);
        if !own_device
            && !group
                .members
                .iter()
                .any(|member| member.public_key == sender && member.role == GroupRole::Admin)
        {
            return;
        }
        if !group
            .members
            .iter()
            .any(|member| member.public_key == state.local_public_key)
        {
            return;
        }
        if let Some(existing) = state.groups.iter_mut().find(|item| item.id == group.id) {
            if !own_device
                && !existing
                    .members
                    .iter()
                    .any(|member| member.public_key == sender && member.role == GroupRole::Admin)
            {
                return;
            }
            *existing = group.clone();
        } else {
            state.groups.push(group.clone());
        }
        broadcast_event(&mut state, Event::GroupChanged(group));
        let _ = self.persist(&state);
    }

    async fn apply_device_sync(&self, peer: [u8; 32], devices: Vec<DeviceRecord>) {
        let sender = hex::encode(peer);
        let mut state = self.state.lock().await;
        if !state
            .devices
            .iter()
            .any(|device| device.id == sender && !device.revoked)
        {
            return;
        }
        for incoming in devices {
            if let Some(existing) = state
                .devices
                .iter_mut()
                .find(|device| device.id == incoming.id)
            {
                if incoming.last_seen_at >= existing.last_seen_at || incoming.revoked {
                    let current = existing.current;
                    *existing = incoming;
                    existing.current = current;
                }
            } else {
                state.devices.push(incoming);
            }
        }
        let current = state.current_device_id.clone();
        for device in &mut state.devices {
            device.current = device.id == current;
        }
        let _ = self.persist(&state);
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_account_state_sync(
        &self,
        peer: [u8; 32],
        connection_policy: ConnectionPolicy,
        apps: Vec<AppRecord>,
        resources: Vec<ResourceRecord>,
        people: Vec<AccountRecord>,
        connection_requests: Vec<ConnectionRequestRecord>,
        tunnels: Vec<TunnelRecord>,
    ) {
        let sender_device = hex::encode(peer);
        let mut state = self.state.lock().await;
        if !state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked)
        {
            return;
        }
        state.connection_policy = connection_policy;
        state.apps = apps;
        state.resources = resources;
        state.people = people;
        state.connection_requests = connection_requests;
        state.tunnels = tunnels;
        let _ = self.persist(&state);
    }

    async fn broadcast_account_state(&self) {
        let (peers, frame) = {
            let state = self.state.lock().await;
            let peers = state
                .devices
                .iter()
                .filter(|device| !device.current && !device.revoked)
                .filter_map(|device| decode_public_key(&device.id).ok())
                .collect();
            let frame = PeerFrame::AccountStateSync {
                connection_policy: state.connection_policy,
                apps: state.apps.clone(),
                resources: state.resources.clone(),
                people: state.people.clone(),
                connection_requests: state.connection_requests.clone(),
                tunnels: state.tunnels.clone(),
            };
            (peers, frame)
        };
        let _ = self.send_peer_frame(peers, frame).await;
    }

    async fn apply_group_delete(&self, peer: [u8; 32], group_id: &str) {
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        let own_device = state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked);
        let Some(group) = state.groups.iter().find(|group| group.id == group_id) else {
            return;
        };
        if !own_device
            && !group
                .members
                .iter()
                .any(|member| member.public_key == sender && member.role == GroupRole::Admin)
        {
            return;
        }
        state.groups.retain(|group| group.id != group_id);
        let _ = self.persist(&state);
    }

    async fn apply_resource_mutation(
        &self,
        peer: [u8; 32],
        group_id: &str,
        resource: ResourceRecord,
        mutation_id: &str,
        mutation: ResourceMutation,
    ) {
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        {
            let state = self.state.lock().await;
            let own_device = state
                .devices
                .iter()
                .any(|device| device.id == sender_device && !device.revoked);
            let authorized = own_device
                || state.groups.iter().any(|group| {
                    group.id == group_id
                        && group.resources.contains(&resource.key)
                        && group
                            .members
                            .iter()
                            .any(|member| member.public_key == sender && member.role.can_write())
                });
            if !authorized || state.seen_mutations.iter().any(|id| id == mutation_id) {
                return;
            }
        }
        let path = self.resource_path(&resource.key);
        if self
            .backends
            .create(path.clone(), resource.kind)
            .await
            .is_err()
        {
            return;
        }
        let applied_mutation = mutation.clone();
        let applied = match mutation {
            ResourceMutation::CoreBlock { block }
                if matches!(
                    resource.kind,
                    ResourceKind::KeyValue | ResourceKind::AppendOnlyLog
                ) =>
            {
                self.backends.append(path, block).await.map(|_| ())
            }
            ResourceMutation::FilePut { path: name, bytes }
                if matches!(
                    resource.kind,
                    ResourceKind::Hyperdrive | ResourceKind::BlobStore
                ) =>
            {
                self.backends
                    .file(path, FileOperation::Put(name, bytes))
                    .await
                    .map(|_| ())
            }
            ResourceMutation::FileDelete { path: name }
                if matches!(
                    resource.kind,
                    ResourceKind::Hyperdrive | ResourceKind::BlobStore
                ) =>
            {
                self.backends
                    .file(path, FileOperation::Delete(name))
                    .await
                    .map(|_| ())
            }
            _ => Err("resource mutation kind does not match resource".into()),
        };
        if applied.is_err() {
            return;
        }
        let mut state = self.state.lock().await;
        if !state.resources.iter().any(|item| item.key == resource.key) {
            state.resources.push(resource.clone());
        }
        state.seen_mutations.push(mutation_id.to_string());
        let file_path = match &applied_mutation {
            ResourceMutation::FilePut { path, .. } | ResourceMutation::FileDelete { path } => {
                Some(path.clone())
            }
            ResourceMutation::CoreBlock { .. } => None,
        };
        let resource_storage_id = storage_id(&resource.key);
        let tombstones = state
            .file_tombstones
            .entry(resource_storage_id.clone())
            .or_default();
        match &applied_mutation {
            ResourceMutation::FilePut { path, .. } => tombstones.retain(|item| item != path),
            ResourceMutation::FileDelete { path } => {
                if !tombstones.contains(path) {
                    tombstones.push(path.clone());
                }
            }
            ResourceMutation::CoreBlock { .. } => {}
        }
        if let Some(path) = file_path {
            state
                .file_revisions
                .entry(resource_storage_id)
                .or_default()
                .insert(path, mutation_id.to_string());
        }
        if state.seen_mutations.len() > 10_000 {
            state.seen_mutations.drain(..1_000);
        }
        broadcast_event(&mut state, Event::ResourceChanged(resource));
        let _ = self.persist(&state);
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
        let connected = network.connected_keys();
        let accounts = self
            .peer_accounts
            .read()
            .map(|accounts| accounts.clone())
            .unwrap_or_default();
        let mut resolved = Vec::new();
        for requested in peers {
            if connected.contains(&requested) {
                resolved.push(requested);
                continue;
            }
            let account_id = hex::encode(requested);
            resolved.extend(accounts.iter().filter_map(|(device, account)| {
                (account == &account_id && connected.contains(device)).then_some(*device)
            }));
        }
        resolved.sort_unstable();
        resolved.dedup();
        let bytes =
            serde_json::to_vec(&frame).map_err(|error| format!("encode peer frame: {error}"))?;
        let mut last_error = None;
        for peer in resolved {
            if let Err(error) = network.send(peer, bytes.clone()).await {
                last_error = Some(error);
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        Ok(())
    }

    async fn broadcast_group(&self, group: GroupRecord) {
        let (local, devices) = {
            let state = self.state.lock().await;
            (state.local_public_key.clone(), state.devices.clone())
        };
        let mut peers = group
            .members
            .iter()
            .filter(|member| member.public_key != local)
            .filter_map(|member| decode_public_key(&member.public_key).ok())
            .collect::<Vec<_>>();
        peers.extend(
            devices
                .into_iter()
                .filter(|device| !device.current && !device.revoked)
                .filter_map(|device| decode_public_key(&device.id).ok()),
        );
        peers.sort_unstable();
        peers.dedup();
        let _ = self
            .send_peer_frame(peers, PeerFrame::GroupSync { group })
            .await;
    }

    async fn broadcast_devices(&self) {
        let (devices, current) = {
            let state = self.state.lock().await;
            (state.devices.clone(), state.current_device_id.clone())
        };
        let peers = devices
            .iter()
            .filter(|device| device.id != current && !device.revoked)
            .filter_map(|device| decode_public_key(&device.id).ok())
            .collect();
        let _ = self
            .send_peer_frame(peers, PeerFrame::DeviceSync { devices })
            .await;
    }

    async fn broadcast_group_delete(&self, group: &GroupRecord) {
        let (local, devices) = {
            let state = self.state.lock().await;
            (state.local_public_key.clone(), state.devices.clone())
        };
        let mut peers = group
            .members
            .iter()
            .filter(|member| member.public_key != local)
            .filter_map(|member| decode_public_key(&member.public_key).ok())
            .collect::<Vec<_>>();
        peers.extend(
            devices
                .into_iter()
                .filter(|device| !device.current && !device.revoked)
                .filter_map(|device| decode_public_key(&device.id).ok()),
        );
        peers.sort_unstable();
        peers.dedup();
        let _ = self
            .send_peer_frame(
                peers,
                PeerFrame::GroupDelete {
                    group_id: group.id.clone(),
                },
            )
            .await;
    }

    async fn broadcast_resource_mutation(
        &self,
        resource: ResourceRecord,
        mutation_id: String,
        mutation: ResourceMutation,
    ) {
        let (groups, local, devices) = {
            let state = self.state.lock().await;
            (
                state
                    .groups
                    .iter()
                    .filter(|group| group.resources.contains(&resource.key))
                    .cloned()
                    .collect::<Vec<_>>(),
                state.local_public_key.clone(),
                state.devices.clone(),
            )
        };
        let mut device_peers = devices
            .iter()
            .filter(|device| !device.current && !device.revoked)
            .filter_map(|device| decode_public_key(&device.id).ok())
            .collect::<Vec<_>>();
        device_peers.sort_unstable();
        device_peers.dedup();
        let _ = self
            .send_peer_frame(
                device_peers,
                PeerFrame::ResourceMutation {
                    group_id: String::new(),
                    resource: resource.clone(),
                    mutation_id: mutation_id.clone(),
                    mutation: mutation.clone(),
                },
            )
            .await;
        for group in groups {
            let mut peers = group
                .members
                .iter()
                .filter(|member| member.public_key != local)
                .filter_map(|member| decode_public_key(&member.public_key).ok())
                .collect::<Vec<_>>();
            peers.sort_unstable();
            peers.dedup();
            let _ = self
                .send_peer_frame(
                    peers,
                    PeerFrame::ResourceMutation {
                        group_id: group.id,
                        resource: resource.clone(),
                        mutation_id: mutation_id.clone(),
                        mutation: mutation.clone(),
                    },
                )
                .await;
        }
    }

    async fn sync_peer(&self, peer: [u8; 32]) {
        let peer_device = hex::encode(peer);
        let public_key = self.peer_account_id(peer);
        let (groups, resources, own_device, devices, tombstones, file_revisions) = {
            let state = self.state.lock().await;
            let own_device = state
                .devices
                .iter()
                .any(|device| device.id == peer_device && !device.revoked);
            let groups = state
                .groups
                .iter()
                .filter(|group| {
                    own_device
                        || group
                            .members
                            .iter()
                            .any(|member| member.public_key == public_key)
                })
                .cloned()
                .collect::<Vec<_>>();
            let resources = if own_device {
                state.resources.clone()
            } else {
                groups
                    .iter()
                    .flat_map(|group| group.resources.iter())
                    .filter_map(|key| state.resources.iter().find(|resource| resource.key == *key))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            (
                groups,
                resources,
                own_device,
                state.devices.clone(),
                state.file_tombstones.clone(),
                state.file_revisions.clone(),
            )
        };
        if own_device {
            let _ = self
                .send_peer_frame(vec![peer], PeerFrame::DeviceSync { devices })
                .await;
            self.broadcast_account_state().await;
        }
        for group in &groups {
            let _ = self
                .send_peer_frame(
                    vec![peer],
                    PeerFrame::GroupSync {
                        group: group.clone(),
                    },
                )
                .await;
        }
        for resource in resources {
            let group_id = groups
                .iter()
                .find(|group| group.resources.contains(&resource.key))
                .map(|group| group.id.clone())
                .unwrap_or_default();
            if !own_device && group_id.is_empty() {
                continue;
            }
            match resource.kind {
                ResourceKind::KeyValue | ResourceKind::AppendOnlyLog => {
                    if let Ok(blocks) = self
                        .backends
                        .blocks(self.resource_path(&resource.key), 0, u32::MAX)
                        .await
                    {
                        for (index, block) in blocks.into_iter().enumerate() {
                            let mutation_id =
                                stable_mutation_id(&resource.key, index as u64, &block);
                            let _ = self
                                .send_peer_frame(
                                    vec![peer],
                                    PeerFrame::ResourceMutation {
                                        group_id: group_id.clone(),
                                        resource: resource.clone(),
                                        mutation_id,
                                        mutation: ResourceMutation::CoreBlock { block },
                                    },
                                )
                                .await;
                        }
                    }
                }
                ResourceKind::Hyperdrive | ResourceKind::BlobStore => {
                    if let Ok(files) = self.backends.files(self.resource_path(&resource.key)).await
                    {
                        for (path, bytes) in files {
                            let mutation_id = file_revisions
                                .get(&storage_id(&resource.key))
                                .and_then(|revisions| revisions.get(&path))
                                .cloned()
                                .unwrap_or_else(|| {
                                    stable_mutation_id(
                                        &resource.key,
                                        0,
                                        &[path.as_bytes(), &bytes].concat(),
                                    )
                                });
                            let _ = self
                                .send_peer_frame(
                                    vec![peer],
                                    PeerFrame::ResourceMutation {
                                        group_id: group_id.clone(),
                                        resource: resource.clone(),
                                        mutation_id,
                                        mutation: ResourceMutation::FilePut { path, bytes },
                                    },
                                )
                                .await;
                        }
                    }
                    if let Some(paths) = tombstones.get(&storage_id(&resource.key)) {
                        for path in paths {
                            let mutation_id = file_revisions
                                .get(&storage_id(&resource.key))
                                .and_then(|revisions| revisions.get(path))
                                .cloned()
                                .unwrap_or_else(|| {
                                    let payload = [b"delete:".as_slice(), path.as_bytes()].concat();
                                    stable_mutation_id(&resource.key, 0, &payload)
                                });
                            let _ = self
                                .send_peer_frame(
                                    vec![peer],
                                    PeerFrame::ResourceMutation {
                                        group_id: group_id.clone(),
                                        resource: resource.clone(),
                                        mutation_id,
                                        mutation: ResourceMutation::FileDelete {
                                            path: path.clone(),
                                        },
                                    },
                                )
                                .await;
                        }
                    }
                }
            }
        }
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
        let result = persist_state(&self.base_path, state, self.state_key.as_ref());
        if result.is_ok() {
            self.event_notify.notify_waiters();
        }
        result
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

        let path = self.resource_path(&key);
        let public_key = match self.backends.create(path, registration.kind).await {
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
        if let Err(error) = self.persist(&state) {
            return rejected("storage", &error);
        }
        drop(state);
        self.broadcast_account_state().await;
        Response::Resource(resource)
    }

    fn resource_path(&self, key: &ResourceKey) -> PathBuf {
        self.service_path().join("resources").join(storage_id(key))
    }

    async fn owned_resource(
        &self,
        app_id: &str,
        resource_id: &str,
        kinds: &[ResourceKind],
    ) -> Result<ResourceRecord, Box<Response>> {
        let state = self.state.lock().await;
        let resource = state
            .resources
            .iter()
            .find(|item| item.key.app_id == app_id && item.key.resource_id == resource_id)
            .cloned()
            .ok_or_else(|| {
                Box::new(rejected(
                    "not_found",
                    "application resource is not registered",
                ))
            })?;
        if !kinds.contains(&resource.kind) {
            return Err(Box::new(rejected(
                "resource_kind",
                "operation is invalid for this resource kind",
            )));
        }
        Ok(resource)
    }

    async fn ensure_resource_write(&self, resource: &ResourceRecord) -> Result<(), Box<Response>> {
        let state = self.state.lock().await;
        let shared_groups = state
            .groups
            .iter()
            .filter(|group| group.resources.contains(&resource.key))
            .collect::<Vec<_>>();
        if shared_groups.is_empty()
            || shared_groups.iter().any(|group| {
                group.members.iter().any(|member| {
                    member.public_key == state.local_public_key && member.role.can_write()
                })
            })
        {
            Ok(())
        } else {
            Err(Box::new(rejected(
                "permission_denied",
                "the local account has spectator access to this resource",
            )))
        }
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
            Err(response) => return *response,
        };
        let drive_path = self.resource_path(&resource.key);
        let mutation = match &operation {
            FileOperation::Put(path, bytes) => Some(ResourceMutation::FilePut {
                path: path.clone(),
                bytes: bytes.clone(),
            }),
            FileOperation::Delete(path) => {
                Some(ResourceMutation::FileDelete { path: path.clone() })
            }
            FileOperation::Get(_) => None,
        };
        if mutation.is_some()
            && let Err(response) = self.ensure_resource_write(&resource).await
        {
            return *response;
        }
        match self.backends.file(drive_path, operation).await {
            Ok(FileResult::Applied) => {
                if let Some(mutation) = mutation {
                    let mutation_id = hex::encode(rand::random::<[u8; 32]>());
                    let mutation_path = match &mutation {
                        ResourceMutation::FilePut { path, .. }
                        | ResourceMutation::FileDelete { path } => path.clone(),
                        ResourceMutation::CoreBlock { .. } => unreachable!("file operation"),
                    };
                    {
                        let mut state = self.state.lock().await;
                        let resource_storage_id = storage_id(&resource.key);
                        let tombstones = state
                            .file_tombstones
                            .entry(resource_storage_id.clone())
                            .or_default();
                        match &mutation {
                            ResourceMutation::FilePut { path, .. } => {
                                tombstones.retain(|item| item != path);
                            }
                            ResourceMutation::FileDelete { path } => {
                                if !tombstones.contains(path) {
                                    tombstones.push(path.clone());
                                }
                            }
                            ResourceMutation::CoreBlock { .. } => {}
                        }
                        state
                            .file_revisions
                            .entry(resource_storage_id)
                            .or_default()
                            .insert(mutation_path, mutation_id.clone());
                        if let Err(error) = self.persist(&state) {
                            return rejected("storage", &error);
                        }
                    }
                    self.broadcast_resource_mutation(resource, mutation_id, mutation)
                        .await;
                }
                Response::Applied
            }
            Ok(FileResult::Value(value)) => Response::Value(value),
            Err(error) => rejected("storage", &error),
        }
    }

    async fn file_list(&self, app_id: &str, resource_id: String, prefix: String) -> Response {
        let resource = match self
            .owned_resource(
                app_id,
                &resource_id,
                &[ResourceKind::Hyperdrive, ResourceKind::BlobStore],
            )
            .await
        {
            Ok(resource) => resource,
            Err(response) => return *response,
        };
        match self.backends.files(self.resource_path(&resource.key)).await {
            Ok(files) => Response::Files(
                files
                    .into_iter()
                    .filter(|(path, _)| prefix.is_empty() || path.starts_with(&prefix))
                    .map(|(path, bytes)| FileEntry {
                        path,
                        size: bytes.len() as u64,
                        content_hash: content_digest(&bytes),
                    })
                    .collect(),
            ),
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_account_state().await;
                Response::App(app)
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
                self.broadcast_account_state().await;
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
            Request::SetConnectionPolicy { policy } => {
                let mut state = self.state.lock().await;
                state.connection_policy = policy;
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_account_state().await;
                Response::Applied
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
                let peer = decode_public_key(&public_key).expect("validated public key");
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
                let mutually_accepted = if let Some(index) = mutual {
                    state.connection_requests.remove(index);
                    let account =
                        upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
                    push_event(&mut state, app_id, Event::ConnectionChanged(account));
                    true
                } else if !state
                    .connection_requests
                    .iter()
                    .any(|item| item.public_key == public_key && !item.incoming)
                {
                    state.connection_requests.push(ConnectionRequestRecord {
                        id: new_id(),
                        public_key: public_key.clone(),
                        incoming: false,
                        message,
                        created_at: unix_millis(),
                    });
                    false
                } else {
                    false
                };
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                if let Some(network) = &self.network {
                    if let Err(error) = network.connect_account(peer).await {
                        return rejected("network", &error);
                    }
                    if network.connected_keys().contains(&peer) {
                        self.handle_peer_connected(peer).await;
                    }
                }
                if mutually_accepted {
                    let _ = self
                        .send_peer_frame(
                            vec![peer],
                            PeerFrame::ConnectionDecision { accepted: true },
                        )
                        .await;
                    self.sync_peer(peer).await;
                }
                Response::Applied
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                let peer = decode_public_key(&request.public_key).expect("validated request key");
                drop(state);
                let response = match self
                    .send_peer_frame(
                        vec![peer],
                        PeerFrame::ConnectionDecision { accepted: accept },
                    )
                    .await
                {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("network", &error),
                };
                if accept && response == Response::Applied {
                    self.sync_peer(peer).await;
                }
                response
            }
            Request::Disconnect { public_key } => {
                let peer = match decode_public_key(&public_key) {
                    Ok(peer) => peer,
                    Err(error) => return rejected("public_key", &error),
                };
                let mut state = self.state.lock().await;
                state
                    .people
                    .retain(|account| account.public_key != public_key);
                state
                    .connection_requests
                    .retain(|request| request.public_key != public_key);
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                let _ = self
                    .send_peer_frame(vec![peer], PeerFrame::Disconnect)
                    .await;
                if let Some(network) = &self.network {
                    network.disconnect(peer);
                }
                Response::Applied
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
                let mut invite = DeviceInvite {
                    account_public_key: state.local_public_key.clone(),
                    device_public_key: state.current_device_id.clone(),
                    code: format_device_invite_code(),
                    expires_at: now + expires_in_ms.min(MAX_DEVICE_INVITE_LIFETIME_MS),
                    endpoints: Vec::new(),
                };
                state.device_invites.push(StoredDeviceInvite {
                    code_hash: hash_device_invite(&invite.code),
                    expires_at: invite.expires_at,
                });
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                if let Some(network) = &self.network
                    && let Err(error) = network.announce_pairing_code(&invite.code).await
                {
                    return rejected("network", &error);
                }
                if let Some(network) = &self.network {
                    invite.endpoints = network.local_endpoints().await;
                }
                Response::DeviceInvite(invite)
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
            Request::RespondToDevicePairing { request_id, accept } => {
                let now = unix_millis();
                let mut state = self.state.lock().await;
                state
                    .device_pairing_requests
                    .retain(|request| request.expires_at > now);
                let Some(index) = state
                    .device_pairing_requests
                    .iter()
                    .position(|request| request.id == request_id)
                else {
                    return rejected(
                        "not_found",
                        "device pairing request does not exist or expired",
                    );
                };
                let request = state.device_pairing_requests.remove(index);
                let peer = match decode_public_key(&request.id) {
                    Ok(peer) => peer,
                    Err(error) => return rejected("device", &error),
                };
                let mut approved = false;
                if accept {
                    let Some(invite_index) = state.device_invites.iter().position(|invite| {
                        invite.expires_at > now && invite.code_hash == request.code_hash
                    }) else {
                        return rejected("device_invite", "device invite expired before approval");
                    };
                    state.device_invites.remove(invite_index);
                    if !state.devices.iter().any(|device| device.id == request.id) {
                        let device = DeviceRecord {
                            id: request.id.clone(),
                            name: request.device_name,
                            platform: request.platform,
                            added_at: now,
                            last_seen_at: now,
                            current: false,
                            revoked: false,
                        };
                        state.devices.push(device.clone());
                        broadcast_event(&mut state, Event::DeviceChanged(device));
                    }
                    approved = true;
                }
                let devices = state.devices.clone();
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                let Some(network) = &self.network else {
                    return rejected("network", "peer network is not running");
                };
                let frame = if approved {
                    let Some(seed) = self.pairing_seed else {
                        return rejected("identity", "account seed is unavailable");
                    };
                    PeerFrame::DevicePairApproved {
                        seed: seed.to_vec(),
                        devices,
                    }
                } else {
                    PeerFrame::DevicePairDenied {
                        reason: "An account device declined the request".into(),
                    }
                };
                let response = match serde_json::to_vec(&frame) {
                    Ok(bytes) => match network.send(peer, bytes).await {
                        Ok(()) => Response::Applied,
                        Err(error) => rejected("network", &error),
                    },
                    Err(error) => rejected("protocol", &error.to_string()),
                };
                if approved && response == Response::Applied {
                    self.broadcast_devices().await;
                }
                response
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_devices().await;
                Response::Applied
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                if let Ok(peer) = decode_public_key(&device_id) {
                    let _ = self
                        .send_peer_frame(vec![peer], PeerFrame::Disconnect)
                        .await;
                    if let Some(network) = &self.network {
                        network.disconnect(peer);
                    }
                }
                self.broadcast_devices().await;
                Response::Applied
            }

            Request::ListGroups => Response::Groups(self.state.lock().await.groups.clone()),
            Request::CreateGroup { name } => self.create_group(app_id, name).await,
            Request::DeleteGroup { group_id } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                let removed = state.groups.remove(index);
                let target = Target::Group {
                    group_id: group_id.clone(),
                };
                for tunnel in &mut state.tunnels {
                    tunnel.allowed.retain(|allowed| allowed != &target);
                }
                state.sessions.retain(|session| session.target != target);
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group_delete(&removed).await;
                Response::Applied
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
                push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group(group).await;
                Response::Applied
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
                push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group(group).await;
                Response::Applied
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
                push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group(group).await;
                Response::Applied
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
                push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group(group).await;
                Response::Applied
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
                push_event(&mut state, app_id, Event::GroupChanged(group.clone()));
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_group(group).await;
                Response::Applied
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
                    Err(response) => return *response,
                };
                let block = match encode_kv_operation(&self.state, key, Some(value)).await {
                    Ok(block) => block,
                    Err(error) => return rejected("storage", &error),
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                let length = match self
                    .backends
                    .append(self.resource_path(&resource.key), block.clone())
                    .await
                {
                    Ok(length) => length,
                    Err(error) => return rejected("storage", &error),
                };
                let mutation_id = stable_mutation_id(&resource.key, length - 1, &block);
                self.broadcast_resource_mutation(
                    resource,
                    mutation_id,
                    ResourceMutation::CoreBlock { block },
                )
                .await;
                Response::Applied
            }
            Request::KvGet { resource_id, key } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                match self
                    .backends
                    .blocks(self.resource_path(&resource.key), 0, u32::MAX)
                    .await
                    .and_then(|blocks| materialize_kv(&blocks, &key))
                {
                    Ok(value) => Response::Value(value),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvDelete { resource_id, key } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                let block = match encode_kv_operation(&self.state, key, None).await {
                    Ok(block) => block,
                    Err(error) => return rejected("storage", &error),
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                let length = match self
                    .backends
                    .append(self.resource_path(&resource.key), block.clone())
                    .await
                {
                    Ok(length) => length,
                    Err(error) => return rejected("storage", &error),
                };
                let mutation_id = stable_mutation_id(&resource.key, length - 1, &block);
                self.broadcast_resource_mutation(
                    resource,
                    mutation_id,
                    ResourceMutation::CoreBlock { block },
                )
                .await;
                Response::Applied
            }
            Request::LogAppend { resource_id, block } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::AppendOnlyLog])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                let length = match self
                    .backends
                    .append(self.resource_path(&resource.key), block.clone())
                    .await
                {
                    Ok(length) => length,
                    Err(error) => return rejected("storage", &error),
                };
                let mutation_id = stable_mutation_id(&resource.key, length - 1, &block);
                self.broadcast_resource_mutation(
                    resource,
                    mutation_id,
                    ResourceMutation::CoreBlock { block },
                )
                .await;
                Response::Applied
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
                    Err(response) => return *response,
                };
                match self
                    .backends
                    .blocks(self.resource_path(&resource.key), start, limit)
                    .await
                {
                    Ok(blocks) => Response::Blocks(blocks),
                    Err(error) => rejected("storage", &error),
                }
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
            Request::FileList {
                resource_id,
                prefix,
            } => self.file_list(app_id, resource_id, prefix).await,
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_account_state().await;
                Response::Tunnel(tunnel)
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_account_state().await;
                Response::Applied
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
                if let Err(error) = self.persist(&state) {
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_account_state().await;
                Response::Applied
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
            Request::OpenLocalTcpForward { target, tunnel_id } => {
                self.open_local_tcp_forward(app_id, target, tunnel_id).await
            }
            Request::CloseLocalForward { forward_id } => {
                self.close_local_forward(&forward_id).await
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
                    let notified = self.event_notify.notified();
                    let events = {
                        let state = self.state.lock().await;
                        events_after(&state, app_id, after_sequence, limit)
                    };
                    if !events.is_empty() || tokio::time::Instant::now() >= deadline {
                        break Response::Events(events);
                    }
                    if tokio::time::timeout_at(deadline, notified).await.is_err() {
                        break Response::Events(Vec::new());
                    }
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
    let keypair = crate::account::load_keypair();
    let public_key = keypair.as_ref().map(crate::account::public_key_hex);
    let seed = keypair.map(|keypair| keypair.secret_key[..32].try_into().expect("seed length"));
    start_with_pairing_identity_at(
        base_path,
        network,
        public_key,
        seed,
        centeral_sdk::default_endpoint_path(),
    )
    .await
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
    start_with_pairing_identity_at(base_path, network, public_key, None, endpoint_path).await
}

pub async fn start_with_pairing_identity_at(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
    pairing_seed: Option<[u8; 32]>,
    endpoint_path: impl AsRef<Path>,
) -> Result<ServiceRuntime, String> {
    let state_key = pairing_seed.as_ref().map(derive_state_key);
    let mut service = CenteralService::open_with_state_key(base_path, state_key)?;
    if let Some(network) = network {
        service = service.with_network(network.clone());
        service
            .set_current_device_identity(hex::encode(network.local_public_key()))
            .await?;
    }
    if let Some(public_key) = public_key {
        service.set_local_public_key(public_key).await?;
    }
    service = service.with_pairing_seed(pairing_seed);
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
    let state_key = crate::account::load_keypair().map(|keypair| {
        let seed: [u8; 32] = keypair.secret_key[..32].try_into().expect("seed length");
        derive_state_key(&seed)
    });
    snapshot_from_state(load_state(base_path, state_key.as_ref()).unwrap_or_default())
}

/// Loads the encrypted management snapshot for embedders whose account seed
/// is stored outside the desktop account module (notably Android app-private
/// storage).
pub fn load_ui_snapshot_with_seed(base_path: &Path, account_seed: &[u8; 32]) -> UiSnapshot {
    let state_key = derive_state_key(account_seed);
    snapshot_from_state(load_state(base_path, Some(&state_key)).unwrap_or_default())
}

fn snapshot_from_state(state: ServiceState) -> UiSnapshot {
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
        device_pairing_requests: state
            .device_pairing_requests
            .into_iter()
            .filter(|request| request.expires_at > unix_millis())
            .map(|request| request.public())
            .collect(),
    }
}

pub fn import_paired_devices(
    base_path: &Path,
    account_seed: &[u8; 32],
    current_device_id: String,
    device_name: String,
    platform: String,
    mut devices: Vec<DeviceRecord>,
) -> Result<(), String> {
    let key = derive_state_key(account_seed);
    let mut state = load_state(base_path, Some(&key))?;
    let now = unix_millis();
    if let Some(device) = devices
        .iter_mut()
        .find(|device| device.id == current_device_id)
    {
        device.current = true;
        device.last_seen_at = now;
    } else {
        devices.push(DeviceRecord {
            id: current_device_id.clone(),
            name: fallback_name(&device_name, "Android device"),
            platform: fallback_name(&platform, "Android"),
            added_at: now,
            last_seen_at: now,
            current: true,
            revoked: false,
        });
    }
    for device in &mut devices {
        device.current = device.id == current_device_id;
    }
    state.current_device_id = current_device_id;
    state.devices = devices;
    persist_state(base_path, &state, Some(&key))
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

fn decode_public_key(value: &str) -> Result<[u8; 32], String> {
    validate_public_key(value)?;
    hex::decode(value)
        .expect("validated hexadecimal key")
        .try_into()
        .map_err(|_| "public key must contain exactly 32 bytes".to_string())
}

fn storage_id(key: &ResourceKey) -> String {
    let mut hash = Blake2b512::new();
    hash.update((key.app_id.len() as u64).to_be_bytes());
    hash.update(key.app_id.as_bytes());
    hash.update((key.resource_id.len() as u64).to_be_bytes());
    hash.update(key.resource_id.as_bytes());
    hex::encode(&hash.finalize()[..32])
}

fn stable_mutation_id(key: &ResourceKey, index: u64, payload: &[u8]) -> String {
    let mut hash = Blake2b512::new();
    hash.update(storage_id(key));
    hash.update(index.to_be_bytes());
    hash.update(payload);
    hex::encode(&hash.finalize()[..32])
}

fn content_digest(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hex::encode(hash.finalize())
}

fn state_path(base_path: &Path) -> PathBuf {
    base_path.join("service").join("registry.json")
}

fn load_state(base_path: &Path, key: Option<&[u8; 32]>) -> Result<ServiceState, String> {
    let path = state_path(base_path);
    if !path.exists() {
        return Ok(ServiceState::default());
    }
    let mut bytes =
        std::fs::read(path).map_err(|error| format!("read service registry: {error}"))?;
    if bytes.starts_with(b"CTRAL1") {
        let key = key.ok_or_else(|| "service registry is locked".to_string())?;
        if bytes.len() < 30 {
            return Err("encrypted service registry is truncated".into());
        }
        let cipher = XChaCha20Poly1305::new(key.into());
        bytes = cipher
            .decrypt(XNonce::from_slice(&bytes[6..30]), &bytes[30..])
            .map_err(|_| "decrypt service registry: invalid account key".to_string())?;
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("decode service registry: {error}"))
}

fn persist_state(
    base_path: &Path,
    state: &ServiceState,
    key: Option<&[u8; 32]>,
) -> Result<(), String> {
    let path = state_path(base_path);
    let parent = path
        .parent()
        .ok_or_else(|| "service registry has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("create service data: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    let mut bytes =
        serde_json::to_vec_pretty(state).map_err(|error| format!("encode registry: {error}"))?;
    if let Some(key) = key {
        let mut nonce = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new(key.into());
        let encrypted = cipher
            .encrypt(XNonce::from_slice(&nonce), bytes.as_ref())
            .map_err(|_| "encrypt service registry".to_string())?;
        bytes = [b"CTRAL1".as_slice(), nonce.as_slice(), encrypted.as_slice()].concat();
    }
    std::fs::write(&temporary, bytes).map_err(|error| format!("write registry: {error}"))?;
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| format!("replace registry: {error}"))?;
    }
    std::fs::rename(temporary, path).map_err(|error| format!("commit registry: {error}"))
}

fn derive_state_key(seed: &[u8; 32]) -> [u8; 32] {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral/state-at-rest/v1");
    hash.update(seed);
    hash.finalize()[..32].try_into().expect("digest length")
}

async fn encode_kv_operation(
    state: &Arc<Mutex<ServiceState>>,
    key: String,
    value: Option<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let state = state.lock().await;
    let writer_id = if state.current_device_id.is_empty() {
        &state.local_public_key
    } else {
        state.current_device_id.as_str()
    };
    let writer = decode_public_key(writer_id)?;
    drop(state);
    let revision = centeral_core::kv::Revision {
        counter: unix_millis(),
        writer,
    };
    let operation = match value {
        Some(value) => centeral_core::kv::KvOp::put(key, value, revision),
        None => centeral_core::kv::KvOp::delete(key, revision),
    }
    .map_err(|error| error.to_string())?;
    operation.encode().map_err(|error| error.to_string())
}

fn materialize_kv(blocks: &[Vec<u8>], key: &str) -> Result<Option<Vec<u8>>, String> {
    let mut store = centeral_core::kv::KvStore::default();
    for block in blocks {
        store.apply(centeral_core::kv::KvOp::decode(block).map_err(|error| error.to_string())?);
    }
    Ok(store.get(key).map(ToOwned::to_owned))
}

async fn send_network_frame(
    network: &Option<Arc<crate::net::Swarm>>,
    peer: [u8; 32],
    frame: &PeerFrame,
) -> Result<(), String> {
    let network = network
        .as_ref()
        .ok_or_else(|| "network is not running".to_string())?;
    let bytes = serde_json::to_vec(frame).map_err(|error| error.to_string())?;
    network.send(peer, bytes).await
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
type AndroidNotifier = dyn Fn(&str, &NotificationRequest) -> bool + Send + Sync;

#[cfg(target_os = "android")]
static ANDROID_NOTIFIER: std::sync::OnceLock<Arc<AndroidNotifier>> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
pub fn set_android_notification_handler(
    handler: impl Fn(&str, &NotificationRequest) -> bool + Send + Sync + 'static,
) {
    let _ = ANDROID_NOTIFIER.set(Arc::new(handler));
}

#[cfg(target_os = "android")]
async fn show_system_notification(app_id: &str, notification: NotificationRequest) -> bool {
    ANDROID_NOTIFIER
        .get()
        .is_some_and(|handler| handler(app_id, &notification))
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

fn fallback_name(value: &str, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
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
    async fn local_tcp_forwards_are_loopback_only_single_use_and_closeable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let device_id = service.state.lock().await.current_device_id.clone();
        let response = service
            .handle(
                "ssh.app",
                Request::OpenLocalTcpForward {
                    target: Target::device(device_id),
                    tunnel_id: "dev-shell".into(),
                },
            )
            .await;
        let Response::LocalForward(forward) = response else {
            panic!("forward was not created: {response:?}");
        };
        assert_eq!(forward.host, "127.0.0.1");
        assert_ne!(forward.port, 0);
        assert_eq!(
            service
                .handle(
                    "ssh.app",
                    Request::CloseLocalForward {
                        forward_id: forward.id,
                    },
                )
                .await,
            Response::Applied
        );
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
                    Request::SetConnectionPolicy {
                        policy: ConnectionPolicy::Mutual,
                    },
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
    async fn encrypted_connection_requests_apply_open_and_mutual_policy() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service.handle_peer_connected([3; 32]).await;
        assert!(service.state.lock().await.connection_requests.is_empty());
        service
            .handle_peer_frame(
                [3; 32],
                PeerFrame::ConnectionRequest {
                    message: Some("hello".into()),
                },
            )
            .await;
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
                Request::SetConnectionPolicy {
                    policy: ConnectionPolicy::Mutual,
                },
            )
            .await;
        restricted.handle_peer_connected([4; 32]).await;
        assert!(restricted.state.lock().await.connection_requests.is_empty());
        restricted
            .handle_peer_frame([4; 32], PeerFrame::ConnectionRequest { message: None })
            .await;
        let Response::ConnectionRequests(requests) = restricted
            .handle("chat.app", Request::ListConnectionRequests)
            .await
        else {
            panic!("connection request listing failed");
        };
        assert_eq!(requests.len(), 1);
        assert!(requests[0].incoming);
        assert_eq!(
            restricted
                .handle(
                    "chat.app",
                    Request::Connect {
                        public_key: hex::encode([4; 32]),
                        message: None,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = restricted.handle("chat.app", Request::ListPeople).await
        else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);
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
        assert!(!invite.account_public_key.is_empty());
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
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileList {
                        resource_id: "folder".into(),
                        prefix: "/".into(),
                    },
                )
                .await,
            Response::Files(vec![FileEntry {
                path: "/note.txt".into(),
                size: 10,
                content_hash: content_digest(b"persistent"),
            }])
        );
        let storage = storage_id(&ResourceKey {
            app_id: "collaboration.app".into(),
            resource_id: "folder".into(),
        });
        let first_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileDelete {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                    },
                )
                .await,
            Response::Applied
        );
        let delete_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_ne!(first_revision, delete_revision);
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
        let restored_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_ne!(delete_revision, restored_revision);
    }

    #[tokio::test]
    async fn linked_device_can_replicate_an_unshared_resource() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [71; 32];
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "sync.app".into(),
                resource_id: "private-folder".into(),
            },
            display_name: "Private folder".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: String::new(),
            metadata: BTreeMap::new(),
        };
        service
            .apply_resource_mutation(
                peer,
                "",
                resource,
                "device-mutation",
                ResourceMutation::FilePut {
                    path: "phone.txt".into(),
                    bytes: b"from phone".to_vec(),
                },
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "sync.app",
                    Request::FileGet {
                        resource_id: "private-folder".into(),
                        path: "phone.txt".into(),
                    },
                )
                .await,
            Response::Value(Some(b"from phone".to_vec()))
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

    #[tokio::test]
    async fn event_wait_is_woken_without_polling() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let waiter = service.clone();
        let task = tokio::spawn(async move {
            waiter
                .handle(
                    "events.app",
                    Request::WaitEvents {
                        after_sequence: 0,
                        limit: 10,
                        timeout_ms: 5_000,
                    },
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        service
            .handle(
                "events.app",
                Request::RegisterResource(resource("notes", ResourceKind::KeyValue)),
            )
            .await;
        let response = tokio::time::timeout(std::time::Duration::from_millis(500), task)
            .await
            .expect("event waiter was not notified")
            .unwrap();
        assert!(matches!(response, Response::Events(events) if !events.is_empty()));
    }

    #[tokio::test]
    async fn production_registry_is_encrypted_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let seed = [77; 32];
        let state_key = derive_state_key(&seed);
        let service =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(state_key))
                .unwrap();
        service
            .set_local_public_key(hex::encode(peeroxide::KeyPair::from_seed(seed).public_key))
            .await
            .unwrap();
        service
            .handle(
                "private.app",
                Request::RegisterResource(resource("private", ResourceKind::KeyValue)),
            )
            .await;
        service
            .handle(
                "private.app",
                Request::KvPut {
                    resource_id: "private".into(),
                    key: "token".into(),
                    value: b"plaintext-secret".to_vec(),
                },
            )
            .await;
        let registry = std::fs::read(state_path(temp.path())).unwrap();
        assert!(registry.starts_with(b"CTRAL1"));
        assert!(!registry.windows(11).any(|window| window == b"private.app"));
        assert!(
            !registry
                .windows(16)
                .any(|window| window == b"plaintext-secret")
        );
        let state = load_state(temp.path(), Some(&state_key)).unwrap();
        assert_eq!(state.resources.len(), 1);
    }

    #[tokio::test]
    async fn own_device_sync_includes_apps_resources_people_and_tunnels() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([42; 32]).public_key;
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let app = AppRecord {
            id: "ssh.app".into(),
            display_name: "SSH".into(),
            protocols: vec!["ssh".into()],
        };
        let tunnel = TunnelRecord {
            owner_app: app.id.clone(),
            id: "dev-shell".into(),
            display_name: "Dev shell".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: 22,
            allowed: Vec::new(),
        };
        service
            .apply_account_state_sync(
                peer,
                ConnectionPolicy::Mutual,
                vec![app],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                vec![tunnel],
            )
            .await;
        let state = service.state.lock().await;
        assert_eq!(state.connection_policy, ConnectionPolicy::Mutual);
        assert_eq!(state.apps[0].id, "ssh.app");
        assert_eq!(state.tunnels[0].id, "dev-shell");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_real_peers_replicate_kv_and_relay_tcp() {
        let first_temp = tempfile::tempdir().unwrap();
        let second_temp = tempfile::tempdir().unwrap();
        let first_key = peeroxide::KeyPair::from_seed(rand::random());
        let second_key = peeroxide::KeyPair::from_seed(rand::random());
        let first_public = hex::encode(first_key.public_key);
        let second_public = hex::encode(second_key.public_key);
        let first_swarm = crate::net::start(first_key).await.unwrap();
        let second_swarm = crate::net::start(second_key).await.unwrap();
        let first = CenteralService::open(first_temp.path().to_path_buf())
            .unwrap()
            .with_network(first_swarm.clone());
        let second = CenteralService::open(second_temp.path().to_path_buf())
            .unwrap()
            .with_network(second_swarm.clone());
        first
            .set_local_public_key(first_public.clone())
            .await
            .unwrap();
        second
            .set_local_public_key(second_public.clone())
            .await
            .unwrap();
        tokio::spawn(first.clone().run_peer_events());
        tokio::spawn(second.clone().run_peer_events());

        // Have both live swarms seek each other so this integration test does
        // not depend on which public bootstrap node observes an announcement
        // first. Connection policy is still exercised by the service frames.
        second_swarm
            .connect_account(decode_public_key(&first_public).unwrap())
            .await
            .unwrap();

        first
            .handle(
                "sync.app",
                Request::Connect {
                    public_key: second_public.clone(),
                    message: Some("integration test".into()),
                },
            )
            .await;
        let second_peer = decode_public_key(&second_public).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !first_swarm.connected_keys().contains(&second_peer) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        // The network test above verifies the peeroxide Connected event. Calling
        // the service hook here makes this larger test deterministic if that
        // one-shot event raced the service task startup.
        first.handle_peer_connected(second_peer).await;
        let request_id = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                if let Some(request) = second.state.lock().await.connection_requests.first() {
                    break request.id.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            second
                .handle(
                    "sync.app",
                    Request::RespondToConnection {
                        request_id,
                        accept: true,
                    },
                )
                .await,
            Response::Applied
        );

        let group = match first
            .handle(
                "sync.app",
                Request::CreateGroup {
                    name: "Sync".into(),
                },
            )
            .await
        {
            Response::Group(group) => group,
            response => panic!("create group: {response:?}"),
        };
        first
            .handle(
                "sync.app",
                Request::AddGroupMember {
                    group_id: group.id.clone(),
                    public_key: second_public.clone(),
                    role: GroupRole::Member,
                },
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::RegisterResource(resource("calendar", ResourceKind::KeyValue)),
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::ShareResource {
                    group_id: group.id,
                    resource_id: "calendar".into(),
                },
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::KvPut {
                    resource_id: "calendar".into(),
                    key: "event".into(),
                    value: b"lunch".to_vec(),
                },
            )
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if second
                    .handle(
                        "sync.app",
                        Request::KvGet {
                            resource_id: "calendar".into(),
                            key: "event".into(),
                        },
                    )
                    .await
                    == Response::Value(Some(b"lunch".to_vec()))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = echo.accept().await.unwrap();
            let mut bytes = [0; 4];
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            socket.read_exact(&mut bytes).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        });
        second
            .handle(
                "sync.app",
                Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                    id: "echo".into(),
                    display_name: "Echo".into(),
                    transport: TunnelTransport::Tcp,
                    host: "127.0.0.1".into(),
                    port: echo_port,
                }),
            )
            .await;
        second
            .handle(
                "sync.app",
                Request::SetTunnelAccess {
                    tunnel_id: "echo".into(),
                    target: Target::Account {
                        public_key: first_public,
                    },
                    allowed: true,
                },
            )
            .await;
        let session = match first
            .handle(
                "sync.app",
                Request::OpenTunnel {
                    target: Target::Account {
                        public_key: second_public,
                    },
                    tunnel_id: "echo".into(),
                    transport: TunnelTransport::Tcp,
                },
            )
            .await
        {
            Response::Session(session) => session,
            response => panic!("open tunnel: {response:?}"),
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if first
                    .state
                    .lock()
                    .await
                    .sessions
                    .iter()
                    .any(|item| item.id == session.id && item.status == SessionStatus::Open)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            first
                .handle(
                    "sync.app",
                    Request::SessionWrite {
                        session_id: session.id.clone(),
                        payload: b"ping".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let events = first
                    .state
                    .lock()
                    .await
                    .events
                    .get("sync.app")
                    .cloned()
                    .unwrap_or_default();
                if events.iter().any(|event| {
                    matches!(
                        &event.event,
                        Event::SessionData { session_id, payload }
                            if session_id == &session.id && payload == b"ping"
                    )
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_real_peers_pair_device_with_explicit_approval() {
        let first_temp = tempfile::tempdir().unwrap();
        let first_seed = [42u8; 32];
        let first_key = peeroxide::KeyPair::from_seed(first_seed);
        let first_peer = first_key.public_key;
        let first_public = hex::encode(first_peer);
        let first_swarm = crate::net::start(first_key).await.unwrap();
        let first = CenteralService::open_with_state_key(
            first_temp.path().to_path_buf(),
            Some(derive_state_key(&first_seed)),
        )
        .unwrap()
        .with_network(first_swarm.clone())
        .with_pairing_seed(Some(first_seed));
        first
            .set_local_public_key(first_public.clone())
            .await
            .unwrap();
        tokio::spawn(first.clone().run_peer_events());

        let Response::DeviceInvite(invite) = first
            .handle(
                "mgmt",
                Request::CreateDeviceInvite {
                    expires_in_ms: 60_000,
                },
            )
            .await
        else {
            panic!("failed to create device invite");
        };

        let second_seed: [u8; 32] = rand::random();
        let second_key = peeroxide::KeyPair::from_seed(second_seed);
        let second_public = hex::encode(second_key.public_key);
        let second_swarm = crate::net::start(second_key).await.unwrap();

        second_swarm
            .connect_pairing_code(&invite.code)
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if second_swarm.connected_keys().contains(&first_peer) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let req_frame = serde_json::to_vec(&PeerFrame::DevicePairRequest {
            code: invite.code,
            device_name: "Test Secondary".into(),
            platform: "linux".into(),
        })
        .unwrap();
        second_swarm.send(first_peer, req_frame).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let requests = first.state.lock().await.device_pairing_requests.clone();
                if requests.iter().any(|r| r.id == second_public) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let res = first
            .handle(
                "mgmt",
                Request::RespondToDevicePairing {
                    request_id: second_public.clone(),
                    accept: true,
                },
            )
            .await;
        assert_eq!(res, Response::Applied);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(crate::net::NetworkEvent::Frame { peer, bytes }) =
                    second_swarm.receive().await
                    && peer == first_peer
                    && let Ok(PeerFrame::DevicePairApproved { seed, devices }) =
                        serde_json::from_slice(&bytes)
                {
                    assert_eq!(seed, first_seed.to_vec());
                    assert!(devices.iter().any(|d| d.id == second_public));
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
}
#[test]
fn account_device_proofs_bind_the_transport_key_to_the_account() {
    let account_seed = [41; 32];
    let account = SigningKey::from_bytes(&account_seed);
    assert_eq!(
        peeroxide::KeyPair::from_seed(account_seed).public_key,
        account.verifying_key().to_bytes()
    );
    let device = [23; 32];
    let account_id = hex::encode(account.verifying_key().to_bytes());
    let device_id = hex::encode(device);
    let signature = account.sign(&account_hello_bytes(
        &account_id,
        &device_id,
        "Workstation",
        "linux",
    ));
    assert!(verify_account_hello(
        device,
        &account_id,
        &device_id,
        "Workstation",
        "linux",
        &hex::encode(signature.to_bytes())
    ));
    assert!(!verify_account_hello(
        [24; 32],
        &account_id,
        &device_id,
        "Workstation",
        "linux",
        &hex::encode(signature.to_bytes())
    ));
}

#[tokio::test]
async fn signed_recovery_device_hello_enrolls_a_visible_linked_device() {
    let temp = tempfile::tempdir().unwrap();
    let account_seed = [51; 32];
    let account = SigningKey::from_bytes(&account_seed);
    let account_id = hex::encode(account.verifying_key().to_bytes());
    let service = CenteralService::open_with_state_key(
        temp.path().to_path_buf(),
        Some(derive_state_key(&account_seed)),
    )
    .unwrap()
    .with_pairing_seed(Some(account_seed));
    service
        .set_local_public_key(account_id.clone())
        .await
        .unwrap();

    let device = peeroxide::KeyPair::from_seed([52; 32]);
    let device_id = hex::encode(device.public_key);
    let device_name = "Recovered laptop";
    let platform = "linux";
    let signature = account.sign(&account_hello_bytes(
        &account_id,
        &device_id,
        device_name,
        platform,
    ));

    service
        .handle_peer_frame(
            device.public_key,
            PeerFrame::AccountHello {
                account_public_key: account_id,
                device_id: device_id.clone(),
                device_name: device_name.into(),
                platform: platform.into(),
                signature: hex::encode(signature.to_bytes()),
            },
        )
        .await;

    let state = service.state.lock().await;
    let linked = state
        .devices
        .iter()
        .find(|entry| entry.id == device_id)
        .expect("signed recovery device should be enrolled");
    assert_eq!(linked.name, device_name);
    assert_eq!(linked.platform, platform);
    assert!(!linked.current);
    assert!(!linked.revoked);
}
