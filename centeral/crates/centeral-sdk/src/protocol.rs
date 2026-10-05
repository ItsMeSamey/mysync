//! Current alpha IPC model shared by Centeral and local applications.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// An opaque application identifier. Centeral does not interpret its contents.
pub type AppId = String;
/// An opaque, application-scoped resource identifier.
pub type ResourceId = String;

/// Maximum binary response for a file range, including Android Binder clients.
pub const MAX_FILE_GET_RANGE_BYTES: u32 = 32 * 1024;

/// Maximum binary response for a key-value range, including Android Binder clients.
pub const MAX_KV_GET_RANGE_BYTES: u32 = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceKey {
    pub app_id: AppId,
    pub resource_id: ResourceId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    KeyValue,
    AppendOnlyLog,
    Hyperdrive,
    BlobStore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRegistration {
    pub display_name: String,
    #[serde(default)]
    pub protocols: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRecord {
    pub id: AppId,
    pub display_name: String,
    pub protocols: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRegistration {
    pub id: ResourceId,
    pub display_name: String,
    pub kind: ResourceKind,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRecord {
    pub key: ResourceKey,
    pub display_name: String,
    pub kind: ResourceKind,
    pub public_key: String,
    pub metadata: BTreeMap<String, String>,
}

/// A content-addressed file visible in a Hyperdrive or blob resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    /// Lowercase hexadecimal SHA-256 digest of the file bytes.
    pub content_hash: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPolicy {
    /// Anyone may send a request. The receiving device must still approve it.
    #[default]
    Open,
    /// A connection forms only after both accounts independently request it.
    Mutual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    PendingOutgoing,
    PendingIncoming,
    Connected,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub public_key: String,
    pub display_name: Option<String>,
    pub status: ConnectionStatus,
    pub connected_at: Option<u64>,
}

/// One independently revocable device belonging to the local account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// Opaque public device identifier. It is distinct from the account key.
    pub id: String,
    pub name: String,
    /// Operating-system family reported when the device was linked.
    pub platform: String,
    pub added_at: u64,
    pub last_seen_at: u64,
    pub current: bool,
    pub revoked: bool,
}

/// A short-lived, single-use invitation for linking another device.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInvite {
    /// Account to contact when redeeming this invite on another device.
    pub account_public_key: String,
    /// Transport identity of the device that created the invite. Direct
    /// endpoint hints are authenticated against this key.
    pub device_public_key: String,
    pub code: String,
    pub expires_at: u64,
    /// Direct endpoint hints tried before public DHT discovery. These are
    /// short-lived rendezvous hints, not stable account addresses.
    #[serde(default)]
    pub endpoints: Vec<String>,
}

impl std::fmt::Debug for DeviceInvite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceInvite")
            .field("account_public_key", &self.account_public_key)
            .field("device_public_key", &self.device_public_key)
            .field("code", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("endpoints", &self.endpoints)
            .finish()
    }
}

#[derive(Serialize)]
struct DeviceInvitePayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    account_public_key: &'a str,
    device_public_key: &'a str,
    code: &'a str,
    expires_at: u64,
    endpoints: &'a [String],
}

impl DeviceInvite {
    /// Serializes the canonical payload used by QR codes, copy/paste pairing,
    /// and all Centeral frontends. Keep this in the SDK so UIs cannot drift
    /// into subtly different invite formats.
    pub fn pairing_payload(&self) -> serde_json::Result<String> {
        serde_json::to_string(&DeviceInvitePayload {
            kind: "centeral_device_invite",
            account_public_key: &self.account_public_key,
            device_public_key: &self.device_public_key,
            code: &self.code,
            expires_at: self.expires_at,
            endpoints: &self.endpoints,
        })
    }
}

/// A device waiting for explicit approval from an existing account device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePairingRequestRecord {
    pub id: String,
    pub device_name: String,
    pub platform: String,
    pub requested_at: u64,
    pub expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRequestRecord {
    pub id: String,
    pub public_key: String,
    pub incoming: bool,
    pub message: Option<String>,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupRole {
    /// Can manage members, resources, and group metadata.
    Admin,
    /// Can read, create, modify, and remove group data.
    Member,
    /// Can only read group data.
    Spectator,
}

impl GroupRole {
    pub fn can_read(self) -> bool {
        true
    }

    pub fn can_write(self) -> bool {
        matches!(self, Self::Admin | Self::Member)
    }

    pub fn can_admin(self) -> bool {
        self == Self::Admin
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMember {
    pub public_key: String,
    pub role: GroupRole,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRecord {
    pub id: String,
    pub name: String,
    pub members: Vec<GroupMember>,
    pub resources: Vec<ResourceKey>,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Target {
    Account {
        public_key: String,
    },
    Group {
        group_id: String,
    },
    /// Routes to one specific device on the local account.
    /// Own devices are implicitly authorized and never require an ACL grant.
    Device {
        device_id: String,
    },
}

impl Target {
    pub fn device(device_id: impl Into<String>) -> Self {
        Self::Device {
            device_id: device_id.into(),
        }
    }

    /// Accounts and groups require an explicit grant for protected resources
    /// and tunnels. Devices belonging to the same account do not.
    pub fn requires_explicit_permission(&self) -> bool {
        !matches!(self, Self::Device { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTransport {
    /// Ordered reliable bytes: chat delivery, signaling, SSH, desktop control.
    ReliableStream,
    /// Message-boundary-preserving datagrams: voice, video, games, telemetry.
    Datagram,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Requested,
    Open,
    Rejected,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub owner_app: AppId,
    pub target: Target,
    /// App-defined protocol, e.g. `chat`, `ssh`, or `webrtc.signal`.
    pub protocol: String,
    pub transport: SessionTransport,
    pub status: SessionStatus,
    pub metadata: BTreeMap<String, String>,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelTransport {
    Tcp,
    Udp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRegistration {
    pub id: String,
    pub display_name: String,
    pub transport: TunnelTransport,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRecord {
    pub owner_app: AppId,
    pub id: String,
    pub display_name: String,
    pub transport: TunnelTransport,
    pub host: String,
    pub port: u16,
    pub allowed: Vec<Target>,
}

/// A single-use TCP listener on the local loopback interface. The first local
/// client is relayed to a remote Centeral tunnel and the listener then closes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalForwardRecord {
    pub id: String,
    pub session_id: String,
    pub target: Target,
    pub tunnel_id: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationUrgency {
    Low,
    Normal,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRequest {
    pub title: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    /// App-defined identifier returned with the delivery event for correlation.
    pub tag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ConnectionRequest(ConnectionRequestRecord),
    ConnectionChanged(AccountRecord),
    DeviceChanged(DeviceRecord),
    GroupChanged(GroupRecord),
    GroupRemoved {
        group_id: String,
    },
    ResourceChanged(ResourceRecord),
    Message {
        from: String,
        target: Target,
        protocol: String,
        payload: Vec<u8>,
    },
    SessionRequested(SessionRecord),
    SessionChanged(SessionRecord),
    TunnelChanged(TunnelRecord),
    SessionData {
        session_id: String,
        payload: Vec<u8>,
    },
    SessionDatagram {
        session_id: String,
        payload: Vec<u8>,
    },
    NotificationDelivered {
        tag: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub sequence: u64,
    pub created_at: u64,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Ping,
    GetIdentity,
    RegisterApp(AppRegistration),
    UnregisterApp,
    RegisterResource(ResourceRegistration),
    ListResources,

    GetConnectionPolicy,
    SetConnectionPolicy {
        policy: ConnectionPolicy,
    },
    ListPeople,
    ListConnectionRequests,
    Connect {
        public_key: String,
        message: Option<String>,
    },
    RespondToConnection {
        request_id: String,
        accept: bool,
    },
    Disconnect {
        public_key: String,
    },

    ListDevices,
    CreateDeviceInvite {
        expires_in_ms: u64,
    },
    RespondToDevicePairing {
        request_id: String,
        accept: bool,
    },
    RenameDevice {
        device_id: String,
        name: String,
    },
    RevokeDevice {
        device_id: String,
    },

    ListGroups,
    CreateGroup {
        name: String,
    },
    DeleteGroup {
        group_id: String,
    },
    AddGroupMember {
        group_id: String,
        public_key: String,
        role: GroupRole,
    },
    RemoveGroupMember {
        group_id: String,
        public_key: String,
    },
    SetGroupRole {
        group_id: String,
        public_key: String,
        role: GroupRole,
    },
    ShareResource {
        group_id: String,
        resource_id: ResourceId,
    },
    UnshareResource {
        group_id: String,
        resource_id: ResourceId,
    },

    KvPut {
        resource_id: ResourceId,
        key: String,
        value: Vec<u8>,
    },
    KvGet {
        resource_id: ResourceId,
        key: String,
    },
    KvGetRange {
        resource_id: ResourceId,
        key: String,
        offset: u64,
        /// At most `MAX_KV_GET_RANGE_BYTES`; reads stop at EOF.
        length: u32,
    },
    KvGetSnapshotRange {
        resource_id: ResourceId,
        key: String,
        offset: u64,
        /// At most `MAX_KV_GET_RANGE_BYTES`; reads stop at EOF.
        length: u32,
        /// Pin subsequent pages to the first page's lowercase SHA256 content hash.
        #[serde(default)]
        expected_hash: Option<String>,
    },
    KvDelete {
        resource_id: ResourceId,
        key: String,
    },
    LogAppend {
        resource_id: ResourceId,
        block: Vec<u8>,
    },
    LogRead {
        resource_id: ResourceId,
        start: u64,
        limit: u32,
    },
    FilePut {
        resource_id: ResourceId,
        path: String,
        bytes: Vec<u8>,
    },
    FileGet {
        resource_id: ResourceId,
        path: String,
    },
    FileGetRange {
        resource_id: ResourceId,
        path: String,
        offset: u64,
        /// At most `MAX_FILE_GET_RANGE_BYTES`; reads stop at EOF.
        length: u32,
    },
    FileList {
        resource_id: ResourceId,
        /// Empty lists the entire resource; otherwise only this path prefix.
        prefix: String,
    },
    FileDelete {
        resource_id: ResourceId,
        path: String,
    },

    SendMessage {
        target: Target,
        protocol: String,
        payload: Vec<u8>,
    },
    OpenSession {
        target: Target,
        protocol: String,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    },
    AcceptSession {
        session_id: String,
    },
    RejectSession {
        session_id: String,
    },
    SessionWrite {
        session_id: String,
        payload: Vec<u8>,
    },
    SessionSendDatagram {
        session_id: String,
        payload: Vec<u8>,
    },
    CloseSession {
        session_id: String,
    },

    RegisterTunnel(TunnelRegistration),
    ListTunnels,
    SetTunnelAccess {
        tunnel_id: String,
        target: Target,
        allowed: bool,
    },
    RemoveTunnel {
        tunnel_id: String,
    },
    OpenTunnel {
        target: Target,
        tunnel_id: String,
        transport: TunnelTransport,
    },
    OpenLocalTcpForward {
        target: Target,
        tunnel_id: String,
    },
    CloseLocalForward {
        forward_id: String,
    },

    PollEvents {
        after_sequence: u64,
        limit: u32,
    },
    WaitEvents {
        after_sequence: u64,
        limit: u32,
        timeout_ms: u64,
    },
    Notify(NotificationRequest),
}

/// A bounded page and the identity of the coherent value from which it was read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueRange {
    pub value: Option<Vec<u8>>,
    pub content_hash: Option<String>,
    pub total_size: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum Response {
    Pong,
    Identity {
        public_key: String,
        connection_policy: ConnectionPolicy,
    },
    App(AppRecord),
    Resource(ResourceRecord),
    Resources(Vec<ResourceRecord>),
    ConnectionPolicy(ConnectionPolicy),
    People(Vec<AccountRecord>),
    ConnectionRequests(Vec<ConnectionRequestRecord>),
    Device(DeviceRecord),
    Devices(Vec<DeviceRecord>),
    DeviceInvite(DeviceInvite),
    Group(GroupRecord),
    Groups(Vec<GroupRecord>),
    Session(SessionRecord),
    Tunnel(TunnelRecord),
    LocalForward(LocalForwardRecord),
    Tunnels(Vec<TunnelRecord>),
    Events(Vec<EventRecord>),
    Value(Option<Vec<u8>>),
    ValueRange(ValueRange),
    Files(Vec<FileEntry>),
    Blocks(Vec<Vec<u8>>),
    Applied,
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Envelope {
    pub token: String,
    pub app_id: AppId,
    pub request: Request,
}

/// App IDs are opaque. Only an empty or unreasonably large value is rejected.
pub fn validate_app_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024
}

pub fn validate_resource_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024
}

pub fn validate_protocol(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_and_resource_ids_are_opaque_strings() {
        assert!(validate_app_id("com.somebody/calendar"));
        assert!(validate_app_id("Calendar App 日本語 #2"));
        assert!(validate_resource_id("../../still-not-a-path"));
        assert!(!validate_app_id(""));
        assert!(!validate_resource_id(""));
    }

    #[test]
    fn snapshot_range_wire_preserves_optional_identity_and_byte_arrays() {
        let request: Request = serde_json::from_value(serde_json::json!({
            "operation": "kv_get_snapshot_range", "resource_id": "kv", "key": "manifest", "offset": 0, "length": 32768
        })).unwrap();
        assert!(matches!(
            request,
            Request::KvGetSnapshotRange {
                expected_hash: None,
                ..
            }
        ));
        let response = Response::ValueRange(ValueRange {
            value: Some(vec![0, 128, 255]),
            content_hash: Some("a".repeat(64)),
            total_size: 3,
        });
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(encoded["result"], "value_range");
        assert_eq!(encoded["data"]["value"], serde_json::json!([0, 128, 255]));
        assert_eq!(
            serde_json::from_value::<Response>(encoded).unwrap(),
            response
        );
    }

    #[test]
    fn device_invite_debug_redacts_pairing_capability() {
        let code = "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".to_string();
        let invite = DeviceInvite {
            account_public_key: "aa".repeat(32),
            device_public_key: "bb".repeat(32),
            code: code.clone(),
            expires_at: 42,
            endpoints: vec!["127.0.0.1:1234".into()],
        };
        let debug = format!("{invite:?}");

        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(&code));
    }

    #[test]
    fn device_invite_pairing_payload_has_one_canonical_wire_shape() {
        let invite = DeviceInvite {
            account_public_key: "aa".repeat(32),
            device_public_key: "bb".repeat(32),
            code: "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(),
            expires_at: 42,
            endpoints: vec!["127.0.0.1:1234".into()],
        };
        let payload: serde_json::Value =
            serde_json::from_str(&invite.pairing_payload().unwrap()).unwrap();
        assert_eq!(payload["type"], "centeral_device_invite");
        assert_eq!(payload["account_public_key"], invite.account_public_key);
        assert_eq!(payload["device_public_key"], invite.device_public_key);
        assert_eq!(payload["code"], invite.code);
        assert_eq!(payload["expires_at"], 42);
        assert_eq!(payload["endpoints"][0], "127.0.0.1:1234");
    }

    #[test]
    fn roles_have_expected_capabilities() {
        assert!(GroupRole::Admin.can_admin());
        assert!(GroupRole::Admin.can_write());
        assert!(GroupRole::Member.can_write());
        assert!(!GroupRole::Member.can_admin());
        assert!(GroupRole::Spectator.can_read());
        assert!(!GroupRole::Spectator.can_write());
    }

    #[test]
    fn own_devices_are_implicit_permission_targets() {
        assert!(!Target::device("laptop").requires_explicit_permission());
        assert!(
            Target::Account {
                public_key: "peer".into()
            }
            .requires_explicit_permission()
        );
    }
}
