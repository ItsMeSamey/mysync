use crate::framing::{read_json, write_json};
use crate::protocol::{
    AccountRecord, AppRecord, AppRegistration, ConnectionPolicy, ConnectionRequestRecord,
    DeviceInvite, DeviceRecord, EventRecord, FileEntry, GroupRecord, GroupRole,
    NotificationRequest, Request, ResourceKind, ResourceRecord, ResourceRegistration, Response,
    SessionRecord, SessionTransport, Target, TunnelRecord, TunnelRegistration, TunnelTransport,
    validate_app_id, validate_protocol, validate_resource_id,
};
use crate::{Endpoint, Error, Result, default_endpoint_path};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// Persistent IPC client used by any local P2P application.
pub struct Client {
    app_id: String,
    token: String,
    endpoint_path: std::path::PathBuf,
    stream: Mutex<TcpStream>,
}

impl Client {
    /// Discovers the running Centeral provider for the current OS user.
    pub async fn connect(app_id: impl Into<String>) -> Result<Self> {
        Self::connect_to(app_id, default_endpoint_path()).await
    }

    pub async fn connect_to(
        app_id: impl Into<String>,
        endpoint_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let app_id = app_id.into();
        if !validate_app_id(&app_id) {
            return Err(Error::InvalidAppId(app_id));
        }
        let endpoint_path = endpoint_path.as_ref().to_path_buf();
        let bytes = tokio::fs::read(&endpoint_path)
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Error::NotRunning,
                _ => Error::Io(error),
            })?;
        let endpoint: Endpoint = serde_json::from_slice(&bytes)?;
        let stream = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .map_err(|_| Error::NotRunning)?;
        Ok(Self {
            app_id,
            token: endpoint.token,
            endpoint_path,
            stream: Mutex::new(stream),
        })
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Opens a second connection suitable for a blocking `wait_events` loop
    /// while the original client remains available for writes.
    pub async fn event_client(&self) -> Result<Self> {
        Self::connect_to(self.app_id.clone(), &self.endpoint_path).await
    }

    pub async fn request(&self, request: Request) -> Result<Response> {
        let envelope = crate::protocol::Envelope {
            token: self.token.clone(),
            app_id: self.app_id.clone(),
            request,
        };
        let mut stream = self.stream.lock().await;
        write_json(&mut *stream, &envelope).await?;
        match read_json(&mut *stream).await? {
            Response::Error { code, message } => Err(Error::Rejected { code, message }),
            response => Ok(response),
        }
    }

    pub async fn register_app(
        &self,
        display_name: impl Into<String>,
        protocols: Vec<String>,
    ) -> Result<AppRecord> {
        match self
            .request(Request::RegisterApp(AppRegistration {
                display_name: display_name.into(),
                protocols,
            }))
            .await?
        {
            Response::App(app) => Ok(app),
            response => unexpected(response),
        }
    }

    /// Removes this application's registration and all provider-owned resources
    /// and tunnel registrations belonging to it.
    pub async fn unregister_app(&self) -> Result<()> {
        self.expect_applied(Request::UnregisterApp).await
    }

    pub async fn register_resource(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        kind: ResourceKind,
        metadata: BTreeMap<String, String>,
    ) -> Result<ResourceRecord> {
        let id = id.into();
        if !validate_resource_id(&id) {
            return Err(Error::InvalidResourceId(id));
        }
        match self
            .request(Request::RegisterResource(ResourceRegistration {
                id,
                display_name: display_name.into(),
                kind,
                metadata,
            }))
            .await?
        {
            Response::Resource(resource) => Ok(resource),
            response => unexpected(response),
        }
    }

    pub async fn list_resources(&self) -> Result<Vec<ResourceRecord>> {
        match self.request(Request::ListResources).await? {
            Response::Resources(resources) => Ok(resources),
            response => unexpected(response),
        }
    }

    pub async fn identity(&self) -> Result<(String, ConnectionPolicy)> {
        match self.request(Request::GetIdentity).await? {
            Response::Identity {
                public_key,
                connection_policy,
            } => Ok((public_key, connection_policy)),
            response => unexpected(response),
        }
    }

    pub async fn connection_policy(&self) -> Result<ConnectionPolicy> {
        match self.request(Request::GetConnectionPolicy).await? {
            Response::ConnectionPolicy(policy) => Ok(policy),
            response => unexpected(response),
        }
    }

    pub async fn set_connection_policy(&self, policy: ConnectionPolicy) -> Result<()> {
        self.expect_applied(Request::SetConnectionPolicy { policy })
            .await
    }

    pub async fn people(&self) -> Result<Vec<AccountRecord>> {
        match self.request(Request::ListPeople).await? {
            Response::People(people) => Ok(people),
            response => unexpected(response),
        }
    }

    pub async fn connection_requests(&self) -> Result<Vec<ConnectionRequestRecord>> {
        match self.request(Request::ListConnectionRequests).await? {
            Response::ConnectionRequests(requests) => Ok(requests),
            response => unexpected(response),
        }
    }

    pub async fn connect_account(
        &self,
        public_key: impl Into<String>,
        message: Option<String>,
    ) -> Result<()> {
        self.expect_applied(Request::Connect {
            public_key: public_key.into(),
            message,
        })
        .await
    }

    pub async fn respond_to_connection(&self, request_id: &str, accept: bool) -> Result<()> {
        self.expect_applied(Request::RespondToConnection {
            request_id: request_id.into(),
            accept,
        })
        .await
    }

    pub async fn disconnect_account(&self, public_key: &str) -> Result<()> {
        self.expect_applied(Request::Disconnect {
            public_key: public_key.into(),
        })
        .await
    }

    /// Lists every linked device on the account, including revoked devices.
    pub async fn devices(&self) -> Result<Vec<DeviceRecord>> {
        match self.request(Request::ListDevices).await? {
            Response::Devices(devices) => Ok(devices),
            response => unexpected(response),
        }
    }

    /// Creates a short-lived, single-use code for linking another device.
    pub async fn create_device_invite(
        &self,
        expires_in: std::time::Duration,
    ) -> Result<DeviceInvite> {
        match self
            .request(Request::CreateDeviceInvite {
                expires_in_ms: expires_in.as_millis().try_into().unwrap_or(u64::MAX),
            })
            .await?
        {
            Response::DeviceInvite(invite) => Ok(invite),
            response => unexpected(response),
        }
    }

    /// Consumes an invite and links a new independently addressable device.
    pub async fn join_device(
        &self,
        code: impl Into<String>,
        device_name: impl Into<String>,
        platform: impl Into<String>,
    ) -> Result<DeviceRecord> {
        match self
            .request(Request::JoinDeviceInvite {
                code: code.into(),
                device_name: device_name.into(),
                platform: platform.into(),
            })
            .await?
        {
            Response::Device(device) => Ok(device),
            response => unexpected(response),
        }
    }

    /// Accepts or rejects a device that redeemed a pairing invite.
    pub async fn respond_to_device_pairing(
        &self,
        request_id: &str,
        accept: bool,
    ) -> Result<()> {
        self.expect_applied(Request::RespondToDevicePairing {
            request_id: request_id.into(),
            accept,
        })
        .await
    }

    pub async fn rename_device(&self, device_id: &str, name: impl Into<String>) -> Result<()> {
        self.expect_applied(Request::RenameDevice {
            device_id: device_id.into(),
            name: name.into(),
        })
        .await
    }

    pub async fn revoke_device(&self, device_id: &str) -> Result<()> {
        self.expect_applied(Request::RevokeDevice {
            device_id: device_id.into(),
        })
        .await
    }

    pub async fn groups(&self) -> Result<Vec<GroupRecord>> {
        match self.request(Request::ListGroups).await? {
            Response::Groups(groups) => Ok(groups),
            response => unexpected(response),
        }
    }

    pub async fn create_group(&self, name: impl Into<String>) -> Result<GroupRecord> {
        match self
            .request(Request::CreateGroup { name: name.into() })
            .await?
        {
            Response::Group(group) => Ok(group),
            response => unexpected(response),
        }
    }

    pub async fn delete_group(&self, group_id: &str) -> Result<()> {
        self.expect_applied(Request::DeleteGroup {
            group_id: group_id.into(),
        })
        .await
    }

    pub async fn add_group_member(
        &self,
        group_id: &str,
        public_key: &str,
        role: GroupRole,
    ) -> Result<()> {
        self.expect_applied(Request::AddGroupMember {
            group_id: group_id.into(),
            public_key: public_key.into(),
            role,
        })
        .await
    }

    pub async fn remove_group_member(&self, group_id: &str, public_key: &str) -> Result<()> {
        self.expect_applied(Request::RemoveGroupMember {
            group_id: group_id.into(),
            public_key: public_key.into(),
        })
        .await
    }

    pub async fn set_group_role(
        &self,
        group_id: &str,
        public_key: &str,
        role: GroupRole,
    ) -> Result<()> {
        self.expect_applied(Request::SetGroupRole {
            group_id: group_id.into(),
            public_key: public_key.into(),
            role,
        })
        .await
    }

    /// Shares one resource owned by this application with a group.
    pub async fn share_resource(&self, group_id: &str, resource_id: &str) -> Result<()> {
        self.expect_applied(Request::ShareResource {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
        })
        .await
    }

    pub async fn unshare_resource(&self, group_id: &str, resource_id: &str) -> Result<()> {
        self.expect_applied(Request::UnshareResource {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
        })
        .await
    }

    pub async fn kv_put(&self, resource_id: &str, key: &str, value: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::KvPut {
            resource_id: resource_id.into(),
            key: key.into(),
            value,
        })
        .await
    }

    pub async fn kv_get(&self, resource_id: &str, key: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::KvGet {
                resource_id: resource_id.into(),
                key: key.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    pub async fn kv_delete(&self, resource_id: &str, key: &str) -> Result<()> {
        self.expect_applied(Request::KvDelete {
            resource_id: resource_id.into(),
            key: key.into(),
        })
        .await
    }

    pub async fn log_append(&self, resource_id: &str, block: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::LogAppend {
            resource_id: resource_id.into(),
            block,
        })
        .await
    }

    pub async fn log_read(
        &self,
        resource_id: &str,
        start: u64,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>> {
        match self
            .request(Request::LogRead {
                resource_id: resource_id.into(),
                start,
                limit,
            })
            .await?
        {
            Response::Blocks(blocks) => Ok(blocks),
            response => unexpected(response),
        }
    }

    pub async fn file_put(&self, resource_id: &str, path: &str, bytes: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::FilePut {
            resource_id: resource_id.into(),
            path: path.into(),
            bytes,
        })
        .await
    }

    pub async fn file_get(&self, resource_id: &str, path: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::FileGet {
                resource_id: resource_id.into(),
                path: path.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Enumerates files without transferring their contents.
    pub async fn file_list(&self, resource_id: &str, prefix: &str) -> Result<Vec<FileEntry>> {
        match self
            .request(Request::FileList {
                resource_id: resource_id.into(),
                prefix: prefix.into(),
            })
            .await?
        {
            Response::Files(files) => Ok(files),
            response => unexpected(response),
        }
    }

    pub async fn file_delete(&self, resource_id: &str, path: &str) -> Result<()> {
        self.expect_applied(Request::FileDelete {
            resource_id: resource_id.into(),
            path: path.into(),
        })
        .await
    }

    /// Sends one application-defined reliable message to an account or group.
    pub async fn send_message(
        &self,
        target: Target,
        protocol: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<()> {
        let protocol = protocol.into();
        ensure_protocol(&protocol)?;
        self.expect_applied(Request::SendMessage {
            target,
            protocol,
            payload,
        })
        .await
    }

    /// Opens a generic stream or datagram session for calls, SSH, remote
    /// desktop, live collaboration, or any app-defined protocol.
    pub async fn open_session(
        &self,
        target: Target,
        protocol: impl Into<String>,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord> {
        let protocol = protocol.into();
        ensure_protocol(&protocol)?;
        match self
            .request(Request::OpenSession {
                target,
                protocol,
                transport,
                metadata,
            })
            .await?
        {
            Response::Session(session) => Ok(session),
            response => unexpected(response),
        }
    }

    pub async fn accept_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::AcceptSession {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn reject_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::RejectSession {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn session_write(&self, session_id: &str, payload: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::SessionWrite {
            session_id: session_id.into(),
            payload,
        })
        .await
    }

    pub async fn session_send_datagram(&self, session_id: &str, payload: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::SessionSendDatagram {
            session_id: session_id.into(),
            payload,
        })
        .await
    }

    pub async fn close_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::CloseSession {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn register_tunnel(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        transport: TunnelTransport,
        host: impl Into<String>,
        port: u16,
    ) -> Result<TunnelRecord> {
        match self
            .request(Request::RegisterTunnel(TunnelRegistration {
                id: id.into(),
                display_name: display_name.into(),
                transport,
                host: host.into(),
                port,
            }))
            .await?
        {
            Response::Tunnel(tunnel) => Ok(tunnel),
            response => unexpected(response),
        }
    }

    pub async fn tunnels(&self) -> Result<Vec<TunnelRecord>> {
        match self.request(Request::ListTunnels).await? {
            Response::Tunnels(tunnels) => Ok(tunnels),
            response => unexpected(response),
        }
    }

    pub async fn set_tunnel_access(
        &self,
        tunnel_id: &str,
        target: Target,
        allowed: bool,
    ) -> Result<()> {
        self.expect_applied(Request::SetTunnelAccess {
            tunnel_id: tunnel_id.into(),
            target,
            allowed,
        })
        .await
    }

    pub async fn remove_tunnel(&self, tunnel_id: &str) -> Result<()> {
        self.expect_applied(Request::RemoveTunnel {
            tunnel_id: tunnel_id.into(),
        })
        .await
    }

    pub async fn open_tunnel(
        &self,
        target: Target,
        tunnel_id: &str,
        transport: TunnelTransport,
    ) -> Result<SessionRecord> {
        match self
            .request(Request::OpenTunnel {
                target,
                tunnel_id: tunnel_id.into(),
                transport,
            })
            .await?
        {
            Response::Session(session) => Ok(session),
            response => unexpected(response),
        }
    }

    /// Opens a single-use loopback TCP port backed by a remote Centeral
    /// tunnel. This lets unmodified clients such as OpenSSH use Centeral.
    pub async fn open_local_tcp_forward(
        &self,
        target: Target,
        tunnel_id: &str,
    ) -> Result<crate::protocol::LocalForwardRecord> {
        match self
            .request(Request::OpenLocalTcpForward {
                target,
                tunnel_id: tunnel_id.into(),
            })
            .await?
        {
            Response::LocalForward(forward) => Ok(forward),
            response => unexpected(response),
        }
    }

    pub async fn close_local_forward(&self, forward_id: &str) -> Result<()> {
        self.expect_applied(Request::CloseLocalForward {
            forward_id: forward_id.into(),
        })
        .await
    }

    pub async fn poll_events(&self, after_sequence: u64, limit: u32) -> Result<Vec<EventRecord>> {
        match self
            .request(Request::PollEvents {
                after_sequence,
                limit,
            })
            .await?
        {
            Response::Events(events) => Ok(events),
            response => unexpected(response),
        }
    }

    /// Waits until an event is available or the timeout expires.
    pub async fn wait_events(
        &self,
        after_sequence: u64,
        limit: u32,
        timeout: std::time::Duration,
    ) -> Result<Vec<EventRecord>> {
        match self
            .request(Request::WaitEvents {
                after_sequence,
                limit,
                timeout_ms: timeout.as_millis().min(30_000) as u64,
            })
            .await?
        {
            Response::Events(events) => Ok(events),
            response => unexpected(response),
        }
    }

    pub async fn notify(&self, notification: NotificationRequest) -> Result<()> {
        self.expect_applied(Request::Notify(notification)).await
    }

    async fn expect_applied(&self, request: Request) -> Result<()> {
        match self.request(request).await? {
            Response::Applied => Ok(()),
            response => unexpected(response),
        }
    }
}

fn unexpected<T>(response: Response) -> Result<T> {
    Err(Error::Protocol(format!(
        "unexpected response: {response:?}"
    )))
}

fn ensure_protocol(protocol: &str) -> Result<()> {
    if validate_protocol(protocol) {
        Ok(())
    } else {
        Err(Error::Protocol("invalid application protocol id".into()))
    }
}
