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
    // Dedicated routing metadata; no KV/log/file backend.
    OwnedOperationFeed,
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

/// Reserved resource metadata for same-account-only KV/log replication.
/// Providers which do not negotiate account-only capability must not receive it.
pub const ACCOUNT_ONLY_RESOURCE_SCOPE_KEY: &str = "centeral.access_scope";
pub const ACCOUNT_ONLY_RESOURCE_SCOPE_V1: &str = "account_only_v1";
/// Reserved resource ID namespace. Keeps tombstone identity private without an extra index.
pub const ACCOUNT_ONLY_RESOURCE_ID_PREFIX: &str = "account-only-v1:";
/// Separate typed provider route, never a generic register/KV/log resource.
pub const OWNED_OPERATION_RESOURCE_ID_PREFIX: &str = "account-only-v1:mysync-owned-operations-v1:";
pub const OWNED_OPERATION_RESOURCE_SCOPE_V1: &str = "owned_operation_feed_v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRegistration {
    pub id: ResourceId,
    pub display_name: String,
    pub kind: ResourceKind,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// One current source of access to this resource; scopes combine additively.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceAccessGrant {
    LocalOwner { can_write: bool },
    LegacyLocal,
    Group { group_id: String, role: GroupRole },
}

/// Identity-bound local-account rights now. Every operation reauthorizes access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceAccessRecord {
    pub key: ResourceKey,
    pub public_key: String,
    pub can_read: bool,
    pub can_write: bool,
    pub grants: Vec<ResourceAccessGrant>,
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

/// Exact local review identity. Legacy pending requests without a unique
/// persisted revision cannot be approved through the exact-response API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePairingReview {
    pub account_public_key: String,
    pub current_device_id: String,
    pub revision: String,
    pub request: DevicePairingRequestRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePairingReviews {
    pub account_public_key: String,
    pub current_device_id: String,
    pub network_available: bool,
    pub requests: Vec<DevicePairingReview>,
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

/// An atomic review of group access. The opaque revision is a compare-and-set
/// token, not a timestamp; refresh and obtain a new confirmation after rejection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupAccessSnapshot {
    pub group: GroupRecord,
    pub revision: String,
}

/// One resource in the caller application's namespace, bound to its reviewed identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedResourceIdentity {
    pub resource_id: ResourceId,
    pub expected_public_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Target {
    Account {
        public_key: String,
    },
    /// Routes to one authenticated device of a connected external account.
    /// This remains an explicit-permission target; it is not an own device.
    AccountDevice {
        public_key: String,
        device_id: String,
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
    pub fn account_device(public_key: impl Into<String>, device_id: impl Into<String>) -> Self {
        Self::AccountDevice {
            public_key: public_key.into(),
            device_id: device_id.into(),
        }
    }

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

/// The Provider's authenticated, exact peer route for one application session.
/// Never derive this identity from the peer-supplied session metadata or target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPeerRecord {
    pub session_id: String,
    pub account_public_key: String,
    pub device_id: String,
    pub initiated_by_local: bool,
}

/// Volatile provider-issued admission for an exact open own-account reliable
/// session. Hold the original context on the pinned provider client; never refresh
/// or retry a write automatically after uncertain completion or reconnection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionWriteContext {
    pub provider_generation: String,
    /// Android local package grant revision; absent for direct desktop SDK clients.
    pub local_policy_revision: Option<u64>,
    pub expected_account: String,
    pub expected_local_device: String,
    pub session_id: String,
    pub session_created_at: u64,
    pub expected_peer_device: String,
    pub expected_protocol: String,
    pub expected_initiated_by_local: bool,
    pub peer_transport_generation: u64,
}

/// Exact original own-account folder admission, independently guarded from
/// generic session writes. The native provider verifies the durable open
/// operation and registration again at the actual bounded queue commit.
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnAccountFolderContext {
    pub write:SessionWriteContext,
    pub registration:crate::app_unregister::AppRegistrationBinding,
    pub operation:SessionOperationId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionRoute {
    Unknown,
    Direct,
    Relayed,
}

/// Successful authenticated candidate selection matched to a real local IPv4
/// interface mask. This is not proof of physical LAN delivery or measured speed;
/// routing policy and virtual interfaces may still affect the packet path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedLocalCandidate {
    pub endpoint: String,
    pub local_address: String,
    pub netmask: String,
    pub prefix_len: u8,
    pub interface_index: Option<u32>,
    /// Revision within the connection generation, not a global route identity.
    pub revision: u64,
}

/// A local UDP bind associated with one sampled transport route revision.
/// Wildcard addresses remain wildcard; this is not a physical egress interface,
/// an Android Network binding, delivery evidence, or a continuous route pin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportSocketObservation {
    pub local_endpoint: String,
    pub remote_endpoint: String,
    pub route_revision: u64,
}

/// Local observation of generic resource-inventory reconciliation for one
/// authenticated own-device connection generation. This is not a claim about
/// managed transfers, application-specific jobs, or packets reaching a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceInventoryStatus {
    /// The current peer has not supplied its authenticated capability.
    WaitingHello,
    /// The authenticated current peer does not support the inventory protocol.
    Incompatible,
    /// The admitted inventory reconciliation has not reached durable coverage.
    Reconciling,
    /// The original scoped reconciliation has proved its durable inventory coverage.
    Current,
    /// A transient failure is waiting for its original retry deadline.
    RetryWaiting,
    /// The current reconciliation is deferred and has no complete coverage proof.
    Deferred,
}

/// Current authenticated connection generation. Byte counts are application
/// frames, not encrypted wire bytes, file throughput, or delivery acknowledgments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionMetricRecord {
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
    pub route: ConnectionRoute,
    /// Same-account current-generation inventory observation. Absent means unknown,
    /// not an incompatible peer or successful reconciliation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_inventory_status: Option<ResourceInventoryStatus>,
    pub remote_endpoint: Option<String>,
    /// Absent when selection provenance is unavailable or no longer matches the
    /// current direct transport. Never infer this from a private address range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_local_candidate: Option<SelectedLocalCandidate>,
    /// Absent when the socket and route cannot be consistently associated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_socket: Option<TransportSocketObservation>,
    pub sent_frame_bytes: u64,
    pub received_frame_bytes: u64,
    pub sent_frames: u64,
    pub received_frames: u64,
    pub connected_elapsed_ms: u64,
}

/// A durable, application-scoped identity for one session admission attempt.
///
/// Persist a cryptographically random 16-byte namespace (32 lowercase hex digits)
/// and the next nonzero sequence before first dispatch. Reuse that identity after
/// an uncertain response; never allocate a replacement merely because a query
/// returns None. Keep the namespace across ordinary application restarts.
/// Android clients using signed Long counters should allocate only its positive
/// range and persist a fresh namespace on exhaustion; the Rust wire value is u64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionOperationId {
    pub namespace: String,
    pub sequence: u64,
}

impl SessionOperationId {
    pub fn valid_namespace(value: &str) -> bool {
        value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }

    pub fn is_valid(&self) -> bool {
        self.sequence != 0 && Self::valid_namespace(&self.namespace)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelTransport {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelEndpointProtocol {
    #[default]
    Raw,
    ControlledStreamV1,
}

impl TunnelEndpointProtocol {
    pub fn is_raw(&self) -> bool {
        matches!(self, Self::Raw)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRegistration {
    /// Local runtime capability only; never copy this into a replicated record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_capability: Option<crate::host_control::ControlCapability>,
    pub id: String,
    pub display_name: String,
    pub transport: TunnelTransport,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRecord {
    #[serde(default, skip_serializing_if = "TunnelEndpointProtocol::is_raw")]
    pub endpoint_protocol: TunnelEndpointProtocol,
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
    /// True only after the exact remote Provider positively admitted v1.
    #[serde(default)]
    pub stream_control_v1: bool,
    pub id: String,
    pub session_id: String,
    pub target: Target,
    pub tunnel_id: String,
    pub host: String,
    pub port: u16,
}

/// Runtime-only, multi-connection loopback forward owned by one application
/// in one Provider generation. This is separate from LocalForwardRecord.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentForwardRecord {
    pub id: String,
    pub target: Target,
    pub tunnel_id: String,
    pub host: String,
    pub port: u16,
    pub state: PersistentForwardState,
    pub active_connections: u32,
    /// Number admitted since this listener opened, including failed setup.
    pub accepted_connections: u64,
    pub pending_cleanup_connections: u32,
    pub untracked_cleanup_connections: u32,
    pub last_error: Option<String>,
}

/// A point observation of the original child's authenticated transport. A
/// Direct route is not proof of a physical LAN path. Equal present revisions
/// within one transport generation exclude committed route changes, not kernel
/// routing changes. Unknown or missing revisions cannot establish stability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentTcpRouteSnapshot {
    /// Wall-clock observation time, not a duration or RTT measurement.
    pub captured_at_ms: u64,
    pub availability: PersistentTcpRouteAvailability,
    pub route: ConnectionRoute,
    pub route_revision: Option<u64>,
    pub remote_endpoint: Option<String>,
    pub selected_local_candidate: Option<SelectedLocalCandidate>,
    pub transport_socket: Option<TransportSocketObservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentTcpRouteAvailability {
    Observed,
    Unknown,
    Unavailable,
    Replaced,
}

/// Captured only after the real controlled session has been admitted locally.
/// Start/end bracket that child's socket I/O, before remote cleanup settlement.
/// Missing snapshots provide no evidence that socket I/O did or did not occur.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentTcpChildTransport {
    pub session_id: String,
    pub child_forward_id: String,
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
    pub start: Option<PersistentTcpRouteSnapshot>,
    pub end: Option<PersistentTcpRouteSnapshot>,
}

/// A joined listener child, including failed admission. The socket tuple is
/// observed on the accepted socket: local is the listener endpoint, remote is
/// the caller endpoint. Match it to the caller's reversed tuple. Ordinals are
/// unavailable after overflow; neither tuple nor ordinal grants authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentTcpChildObservation {
    pub accepted_ordinal: Option<u64>,
    pub socket_local: Option<String>,
    pub socket_remote: String,
    pub transport: Option<PersistentTcpChildTransport>,
    pub local_closed: bool,
    pub remote_confirmed: bool,
    pub had_error: bool,
}

/// Runtime-only history captured from the original listener during ordinary
/// Close. At most 32 completed children are retained; task failures without a
/// trustworthy result are counted separately. Optional response evidence is
/// not a durable cleanup receipt and does not retain a closed owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentTcpForwardObservations {
    pub forward_id: String,
    pub account_public_key: String,
    pub provider_instance: String,
    pub active_connections: u32,
    pub accepted_connections: u64,
    pub evicted_observations: u64,
    pub missing_child_observations: u64,
    pub children: Vec<PersistentTcpChildObservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentForwardState {
    Listening,
    Closing,
    CleanupPending,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentForwardPendingConnection {
    pub forward_id: String,
    pub session_id: String,
    pub local_closed: bool,
}

/// Closing the listener never reports remote socket cleanup merely because a
/// local worker exited. Retry Close with the SAME listener ID to settle debt;
/// it never reconnects. Missing ownership returns an error, not a clean receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentForwardCloseOutcome {
    pub forward_id: String,
    pub local_closed: bool,
    pub remote_confirmed: bool,
    pub pending_connections: Vec<PersistentForwardPendingConnection>,
    pub untracked_cleanup_connections: u32,
    pub last_error: Option<String>,
}

/// Immutable specification associated with one caller-persisted operation ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistentForwardOperationRequest {
    pub target: Target,
    pub tunnel_id: String,
    pub local_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentForwardOperationPhase {
    Pending,
    Open,
    Closing,
    Closed,
    Failed,
    /// Close was durably ordered before admission; no socket closure is claimed.
    Cancelled,
    /// The original Provider is unavailable; prior cleanup is not inferred.
    Interrupted,
}

/// Durable, application-scoped receipt for a persistent-listener operation.
///
/// Persist the operation ID and request before first dispatch. Reuse both after
/// an uncertain reply through the same pinned Provider. Never reopen a receipt
/// whose `provider_current` is false in a replacement Provider. A missing query
/// response is not a cancellation fence; Close records that fence explicitly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentForwardOperationRecord {
    pub operation_id: SessionOperationId,
    pub account_public_key: String,
    /// Public runtime identity, independent of the IPC bearer credential.
    pub provider_instance: String,
    pub provider_current: bool,
    /// Absent only for a cancellation ordered before its Open request.
    pub request: Option<PersistentForwardOperationRequest>,
    pub phase: PersistentForwardOperationPhase,
    pub forward: Option<PersistentForwardRecord>,
    /// Actual retained closure outcome; absence never means a successful close.
    pub close: Option<PersistentForwardCloseOutcome>,
    pub error: Option<String>,
}

/// A transport-explicit operation envelope. The legacy TCP record and its
/// serialized shape remain unchanged; UDP never populates its TCP close field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportForwardOperationRecord {
    pub transport: TunnelTransport,
    #[serde(flatten)]
    pub operation: PersistentForwardOperationRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_close: Option<UdpForwardCloseOutcome>,
}

/// Ordinary UDP session close does not acknowledge peer socket destruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UdpRemoteSocketJoin {
    NotObserved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdpForwardPendingAssociation {
    pub association_id: String,
    pub operation_id: SessionOperationId,
    pub session_id: Option<String>,
}

/// Local-only UDP stop evidence. A local Provider accepting CloseSession is
/// distinct from a remote join. Uncertain admission/cleanup remains retained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdpForwardCloseOutcome {
    pub forward_id: String,
    pub local_listener_joined: bool,
    pub local_workers_joined: bool,
    /// True for every child that requires CloseSession; positively observed
    /// terminal Rejected admissions never opened and are counted separately.
    pub local_session_closes_accepted: bool,
    pub rejected_admissions: u64,
    pub remote_socket_join: UdpRemoteSocketJoin,
    pub pending_associations: Vec<UdpForwardPendingAssociation>,
    pub untracked_cleanup_associations: u32,
    pub last_error: Option<String>,
}

impl UdpForwardCloseOutcome {
    /// This predicate deliberately makes no remote socket or delivery claim.
    pub fn is_locally_closed(&self) -> bool {
        self.local_listener_joined
            && self.local_workers_joined
            && self.local_session_closes_accepted
            && self.pending_associations.is_empty()
            && self.untracked_cleanup_associations == 0
    }
}

/// Optional ordinary owned-resource write performed while the publication's
/// exact runtime capability remains current. The capability is never in value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRetirement {
    pub resource_id: ResourceId,
    pub key: String,
    pub value: Vec<u8>,
}

/// A bounded, unadmitted publication reservation. No tunnel is published until
/// the returned runtime-only lease is authenticated. The tunnel is a registration
/// receipt; its empty ACL is not an authoritative permission snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedTunnelPublication {
    pub generation: String,
    pub lease: crate::host_control::HostEndpoint,
    pub admission_timeout_ms: u32,
    pub tunnel: TunnelRecord,
}

/// An unadmitted local forward. Its one-use lease must be authenticated before
/// the Provider may create a remote session. This capability is runtime-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedLocalForward {
    pub forward_id: String,
    pub session_id: String,
    pub generation: String,
    pub lease: crate::host_control::HostEndpoint,
    pub admission_timeout_ms: u32,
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

fn enrollment_required_option<'de,D:serde::Deserializer<'de>,T:Deserialize<'de>>(d:D)->Result<Option<T>,D::Error>{
    Option::<T>::deserialize(d)
}

/// Metadata-only explicit local enrollment review. Provider/transport
/// contexts are opaque and local to one exact current provider; neither
/// this receipt nor peer approval establishes app keys or a data grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum EnrollmentLocalRoleV1 { Initiator, Responder }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum EnrollmentDirectionV1 { InitiatorSends, InitiatorReceives }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentAdmissionV1 {
    pub account:String,
    pub local_device:String,
    pub owner_epoch:String,
    pub provider_instance:String,
    pub app_id:String,
    pub registration_revision:String,
    pub peer_device:String,
    pub peer_transport_generation:u64,
    #[serde(deserialize_with="enrollment_required_option")]
    pub local_policy_revision:Option<u64>,
    pub role:EnrollmentLocalRoleV1,
}

/// Provider metadata only: random proposal correlation and direction.
/// No mailbox name/digest, credentials, key, grant, or readable app data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentProposalV1 {
    pub id:String,
    pub app_id:String,
    pub initiator_device:String,
    pub responder_device:String,
    pub operation:SessionOperationId,
    pub direction:EnrollmentDirectionV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum EnrollmentReviewPhaseV1 { Offered, LocalAccepted, PeerAccepted, Retired }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentReceiptV1 {
    pub admission:EnrollmentAdmissionV1,
    pub proposal:EnrollmentProposalV1,
    pub local_review_revision:String,
    #[serde(deserialize_with="enrollment_required_option")]
    pub peer_review_revision:Option<String>,
    pub phase:EnrollmentReviewPhaseV1,
}

/// Retirement-only metadata for a dormant original operation. No live
/// provider/transport context is returned. A recovered phase describes the
/// durable original record, not remotely accepted data or fresh permission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentDormantRetirementV1 {
    pub account:String,
    pub owner_epoch:String,
    pub original_provider_instance:String,
    pub registration_revision:String,
    #[serde(deserialize_with="enrollment_required_option")]
    pub original_local_policy_revision:Option<u64>,
    pub proposal:EnrollmentProposalV1,
    pub local_review_revision:String,
    #[serde(deserialize_with="enrollment_required_option")]
    pub peer_review_revision:Option<String>,
    pub observed_phase:EnrollmentReviewPhaseV1,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag="command",rename_all="snake_case",deny_unknown_fields)]
pub enum EnrollmentControlRequestV1 {
    Capture{peer_device:String,role:EnrollmentLocalRoleV1},
    /// Explicit local initialization for a captured legacy owner with no
    /// epoch; never triggered by a peer offer and does not grant enrollment.
    PrepareOwner{expected:EnrollmentAdmissionV1},
    Pending{expected:EnrollmentAdmissionV1},
    Offer{expected:EnrollmentAdmissionV1,operation:SessionOperationId,direction:EnrollmentDirectionV1},
    Accept{expected:EnrollmentAdmissionV1,proposal:EnrollmentProposalV1},
    Status{expected:EnrollmentAdmissionV1,id:String},
    Retire{receipt:EnrollmentReceiptV1},
    /// Reconcile a retained original initiator operation after lost receipt,
    /// transport loss or Provider restart. Never resends or refreshes it.
    RecoverOperation{original:EnrollmentAdmissionV1,operation:SessionOperationId},
    /// Resolve a lost offer reply on the original live admission without sending.
    LookupOperation{original:EnrollmentAdmissionV1,operation:SessionOperationId,direction:EnrollmentDirectionV1},
    /// Resolve an accepted review on the original live admission without sending.
    LookupReview{original:EnrollmentAdmissionV1,proposal:EnrollmentProposalV1},
    /// Inspect an uncertain responder decision without restoring a transport.
    RecoverReview{original:EnrollmentAdmissionV1,proposal:EnrollmentProposalV1},
    RetireRecovered{receipt:EnrollmentDormantRetirementV1},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag="kind",content="value",rename_all="snake_case",deny_unknown_fields)]
pub enum EnrollmentControlResponseV1 {
    Admission(EnrollmentAdmissionV1),
    Pending(Vec<EnrollmentProposalV1>),
    Receipt(EnrollmentReceiptV1),
    DormantRetirement(EnrollmentDormantRetirementV1),
}

/// One fresh operation distinct from the reviewed control operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedRecordChannelV1 {
    pub proposal: EnrollmentProposalV1,
    pub initiator_review: String,
    pub responder_review: String,
    pub operation: SessionOperationId,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag="action",rename_all="snake_case",deny_unknown_fields)]
pub enum OwnedRecordActionV1 {
    Open { operation: SessionOperationId },
    Inspect,
    Accept { channel: OwnedRecordChannelV1 },
    Write { channel: OwnedRecordChannelV1, sequence:u64, sealed:Vec<u8> },
    Acknowledge { channel: OwnedRecordChannelV1, sequence:u64 },
}
impl std::fmt::Debug for OwnedRecordActionV1 {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.write_str("OwnedRecordActionV1(<redacted>)")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum OwnedRecordPhaseV1 { Opening, Pending, Ready }

/// Local, ephemeral status. A successful write is not a remote cache commit.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedRecordStatusV1 {
    pub channel:OwnedRecordChannelV1,
    pub phase:OwnedRecordPhaseV1,
    pub committed:u64,
    /// Sender-only pending sequence on this exact channel. Missing fields
    /// must fail decoding instead of silently permitting a new admission.
    #[serde(deserialize_with="enrollment_required_option")]
    pub outstanding:Option<u64>,
    #[serde(deserialize_with="enrollment_required_option")]
    pub pending:Option<Vec<u8>>,
}
impl std::fmt::Debug for OwnedRecordStatusV1 {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.write_str("OwnedRecordStatusV1(<redacted>)")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    EnrollmentControlV1{control:EnrollmentControlRequestV1},
    OwnedRecordV1{receipt:Box<EnrollmentReceiptV1>,action:Box<OwnedRecordActionV1>},
    GetNativeFolderProviderIdentity,
    /// Opens an authenticated native execution controller on this connection.
    OpenNativeFolderSession {
        context: crate::native_folder_session::NativeFolderSessionContext,
    },
    ListFolderExports,
    ListAndroidUploadOnlyOffers{device_id:String},
    OpenAndroidUploadOnlySelected{selection:String,#[serde(rename="operation_id")] operation:SessionOperationId},
    ListFolderUploadOffers {
        /// Omitted by existing clients: only the original 8KiB profiles are returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supported_max_chunk_bytes: Option<u32>,
        /// Explicit upload-scoped extension; omitted by existing APIs/wire callers.
        /// Direct Rust constructors add `include_large_chunks: None` to retain the old query.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_large_chunks: Option<bool>,
    },
    GetFolderPolicy(crate::live_folder_policy::FolderPolicyTarget),
    PreviewFolderPolicy(crate::live_folder_policy::FolderPolicyPreviewRequest),
    UpdateFolderPolicy(crate::live_folder_policy::FolderPolicyUpdate),
    BeginFolderRead(crate::live_folder::BeginFolderReadRequest),
    FolderReadOutput(crate::live_folder::FolderReadOutputRequest),
    GetFolderRead(crate::live_folder::FolderReadTicketRequest),
    CloseFolderRead(crate::live_folder::FolderReadTicketRequest),
    RetireFolderReads(crate::live_folder::RetireFolderReadsRequest),
    GetAppRegistrationBinding,
    UnregisterAppIdempotent {
        operation_id: SessionOperationId,
        expected: crate::app_unregister::AppRegistrationBinding,
    },
    GetAppUnregisterOperation {
        operation_id: SessionOperationId,
        expected_account: String,
    },
    CancelAppUnregisterOperation {
        operation_id: SessionOperationId,
        expected: crate::app_unregister::AppRegistrationBinding,
    },
    RetireAppUnregisterThrough {
        namespace: String,
        through: u64,
        expected_account: String,
    },
    /// Explicit versioned upgrade on this already-authenticated IPC connection.
    /// Use vpn_packet_lane::VpnPacketLane; packets after Applied are binary.
    BindVpnPacketLane {
        binding: crate::vpn_packet_lane::VpnPacketBinding,
    },
    BindIncomingVpnPacketLane {
        binding: crate::vpn_packet_lane::IncomingVpnPacketBinding,
    },
    RegisterIncomingVpnPacketGrant {
        approval: crate::vpn_packet_lane::IncomingVpnPacketApproval,
    },
    GetIncomingVpnPacketGrant {
        session_id: String,
        grant_id: String,
    },
    RevokeIncomingVpnPacketGrant {
        session_id: String,
        grant_id: String,
        admission_id: String,
    },
    /// Request review only; approval and execution are internal UI/runtime operations.
    RequestManagedFolderSync {
        operation_id: crate::managed_sync::ManagedSyncOperationId,
        intent: crate::managed_sync::ManagedSyncIntent,
    },
    GetManagedFolderSync {
        operation_id: crate::managed_sync::ManagedSyncOperationId,
    },
    ListManagedFolderSync,
    CancelManagedFolderSync {
        operation_id: crate::managed_sync::ManagedSyncOperationId,
        expected_revision: u64,
    },
    RetireManagedFolderSyncThrough {
        namespace: String,
        through: u64,
    },
    WindowsUnderlay {
        request: crate::underlay::WindowsUnderlayRequest,
    },
    GetUnderlayProviderIdentity,
    GetVpnDnsServiceStatus,
    SetVpnHostAvailability {
        expected_account: String,
        expected_device: String,
        accepting: bool,
        issued_at_unix_millis: u64,
    },
    ObserveVpnHostAvailability {
        expected_account: String,
        expected_device: String,
        account: String,
        device: String,
    },
    PrepareUnderlay {
        intent: crate::underlay::PrepareUnderlay,
    },
    BindUnderlayHelper {
        helper: crate::underlay::BindUnderlayHelper,
    },
    GetUnderlayStatus {
        query: crate::underlay::UnderlayQuery,
    },
    StopUnderlay {
        binding: crate::underlay::LeaseBinding,
    },
    RetireUnderlayOperationsThrough {
        retirement: crate::underlay::RetireUnderlayOperationsThrough,
    },
    GetUnderlayRetiredThrough {
        query: crate::underlay::UnderlayRetirementQuery,
    },
    Ping,
    GetIdentity,
    /// Volatile own-device presentation invalidation. This operation is only
    /// available to the authenticated local desktop Provider channel; it
    /// never consumes registered application event queues.
    WaitDesktopStatusRevision {
        after: Option<u64>,
        timeout_ms: u64,
    },
    GetConnectionMetrics,
    GetStreamControlVersion,
    RegisterApp(AppRegistration),
    UnregisterApp,
    RegisterResource(ResourceRegistration),
    ListResources,
    GetResourceAccess {
        resource_id: String,
        expected_public_key: String,
    },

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
    /// Package-bound linked-device IDs used to shard account-private app data.
    ListAppDataDevices,
    CreateDeviceInvite {
        expires_in_ms: u64,
    },
    RespondToDevicePairing {
        request_id: String,
        accept: bool,
    },
    ListDevicePairingReviews {
        expected_account: String,
        expected_device: String,
    },
    CreateDeviceInviteExact {
        expected_account: String,
        expected_device: String,
        expires_in_ms: u64,
    },
    RespondToDevicePairingExact {
        review: DevicePairingReview,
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
    /// Read-only review token for a current group administrator. Legacy groups
    /// without a persisted revision return group_revision_unavailable.
    GetGroupAccessSnapshot {
        group_id: String,
    },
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
    /// Shares only the resource identity inspected by the caller. No automatic retry.
    ShareResourceIfCurrent {
        group_id: String,
        resource_id: ResourceId,
        expected_public_key: String,
    },
    /// Removes a grant only while the inspected resource identity remains current.
    /// Use UnshareResource explicitly to remove an unavailable resource's stale grant.
    UnshareResourceIfCurrent {
        group_id: String,
        resource_id: ResourceId,
        expected_public_key: String,
    },

    /// Atomically shares 1-4096 unique resources in the caller application namespace.
    /// Every resource identity and the reviewed group revision must still match.
    ShareResourcesIfCurrent {
        group_id: String,
        expected_group_revision: String,
        resources: Vec<ExpectedResourceIdentity>,
    },
    /// Atomically revokes 1-4096 unique, still-present reviewed resources.
    /// Missing-resource cleanup is explicitly separate (UnshareResource).
    UnshareResourcesIfCurrent {
        group_id: String,
        expected_group_revision: String,
        resources: Vec<ExpectedResourceIdentity>,
    },

    /// Exact registration/resource snapshot; only KV Put/Delete are admitted.
    KvGetSnapshotRangeIfCurrent {
        expected: crate::conditional_kv::KvMutationTarget,
        key: String,
        offset: u64,
        length: u32,
        expected_hash: Option<String>,
    },
    /// One coherent full value under the original resource/registration guard.
    /// Bounded by conditional_kv::MAX_VALUE_BYTES; the ordinary page cap is unchanged.
    KvGetSnapshotIfCurrent {
        expected: crate::conditional_kv::KvMutationTarget,
        key: String,
    },
    KvMutateIfCurrent {
        expected: crate::conditional_kv::KvMutationTarget,
        mutation: crate::conditional_kv::KvMutation,
    },
    /// Encrypt application data with an account-derived key scoped to this
    /// authenticated app and one account-only resource.
    SealAppData {
        resource_id: ResourceId,
        value: Vec<u8>,
    },
    /// Open data produced by SealAppData on any linked device for this account.
    OpenAppData {
        resource_id: ResourceId,
        value: Vec<u8>,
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
    /// Additive durable admission; identical operations return the same session.
    OpenSessionIdempotent {
        #[serde(rename = "operation_id")]
        operation: SessionOperationId,
        target: Target,
        protocol: String,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    },
    GetSessionOperation {
        #[serde(rename = "operation_id")]
        operation: SessionOperationId,
    },
    /// Retire only after local durable acknowledgement of the terminal prefix.
    RetireSessionOperationsThrough {
        namespace: String,
        through: u64,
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
    /// Read one current app-owned row; this snapshot is not an admission lease.
    GetSession {
        session_id: String,
    },
    GetSessionPeer {
        session_id: String,
    },
    GetSessionWriteContext {
        session_id: String,
    },
    RejectSession {
        session_id: String,
    },
    SessionWrite {
        session_id: String,
        payload: Vec<u8>,
    },
    SessionWriteIfCurrent {
        context: SessionWriteContext,
        payload: Vec<u8>,
    },
    WriteOwnAccountFolderIfCurrent {context:OwnAccountFolderContext,payload:Vec<u8>},
    CloseOwnAccountFolderIfCurrent {context:OwnAccountFolderContext},
    CheckOwnAccountFolderReadIfCurrent { context: OwnAccountFolderContext, selected: crate::live_folder_catalog::ReadSelection },
    WriteOwnAccountFolderReadIfCurrent { context: OwnAccountFolderContext, selected: crate::live_folder_catalog::ReadSelection, payload: Vec<u8> },
    SessionSendDatagram {
        session_id: String,
        payload: Vec<u8>,
    },
    CloseSession {
        session_id: String,
    },

    RegisterTunnel(TunnelRegistration),
    PrepareControlledTunnelPublication(TunnelRegistration),
    RetireTunnelPublication {
        tunnel_id: String,
        control_capability: crate::host_control::ControlCapability,
        generation: String,
        #[serde(default)]
        retirement: Option<TunnelRetirement>,
    },
    ListTunnels,
    SetTunnelAccess {
        tunnel_id: String,
        target: Target,
        allowed: bool,
    },
    RemoveTunnel {
        tunnel_id: String,
    },
    RemoveControlledTunnel {
        tunnel_id: String,
        control_capability: crate::host_control::ControlCapability,
        #[serde(default)]
        retirement: Option<TunnelRetirement>,
    },
    OpenTunnel {
        target: Target,
        tunnel_id: String,
        transport: TunnelTransport,
    },
    OpenLocalTcpForward {
        target: Target,
        tunnel_id: String,
        #[serde(default)]
        require_stream_control: bool,
    },
    /// Every accepted socket creates a separately authorized v2 session.
    /// local_port=0 chooses an ephemeral port; nonzero binds exactly or fails.
    OpenPersistentTcpForward {
        target: Target,
        tunnel_id: String,
        local_port: u16,
    },
    ListPersistentTcpForwards,
    ClosePersistentTcpForward {
        forward_id: String,
    },
    /// Persist the ID/request before dispatch; retry exactly this operation.
    OpenPersistentTcpForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
    },
    GetPersistentTcpForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
    },
    /// Also durably cancels an unknown ID before a delayed Open can admit it.
    ClosePersistentTcpForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
    },
    /// Retire only terminal receipts already recorded durably by the caller.
    RetirePersistentTcpForwardOperationsThrough {
        namespace: String,
        through: u64,
        expected_account: String,
    },
    /// Transport-explicit durable listener operations. UDP requires one exact
    /// Device/AccountDevice; existing TCP aliases retain their original contract.
    OpenPersistentForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        transport: TunnelTransport,
    },
    GetPersistentForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
        transport: TunnelTransport,
    },
    ClosePersistentForwardOperation {
        operation_id: SessionOperationId,
        expected_account: String,
        transport: TunnelTransport,
    },
    /// Validate the complete mixed-transport terminal prefix before retirement.
    RetirePersistentForwardOperationsThrough {
        namespace: String,
        through: u64,
        expected_account: String,
    },
    PrepareControlledLocalForward {
        target: Target,
        tunnel_id: String,
        #[serde(default)]
        local_echo: bool,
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
    EnrollmentControlV1(EnrollmentControlResponseV1),
    OwnedRecordV1(Box<OwnedRecordStatusV1>),
    NativeFolderTargets(Vec<crate::native_folder_session::NativeFolderPeerTarget>),
    NativeFolderCheck(crate::native_folder_session::NativeCompletedCheck),
    NativeFolderActionCheck(crate::native_folder_session::NativeFolderActionCheck),
    NativeFolderActionKey(Option<crate::folder_run::NativeFolderActionKey>),
    NativeFolderActionsReady,
    NativeFolderProviderIdentity(crate::native_folder_session::NativeFolderSessionContext),
    KvMutation(crate::conditional_kv::KvMutationOutcome),
    FolderExports(Vec<crate::live_folder_catalog::FolderCatalogEntry>),
    FolderUploadOffers(Vec<crate::live_folder_upload::FolderUploadOffer>),
    AndroidUploadOnlyOffers(Vec<crate::android_upload_only::DiscoveredOffer>),
    FolderPolicy(crate::live_folder_policy::FolderPolicyState),
    FolderPolicyPreview(crate::live_folder_policy::FolderPolicyPreview),
    FolderRead(crate::live_folder::FolderReadTicket),
    FolderReadsRetired(crate::live_folder::FolderReadsRetired),
    AppRegistrationBinding(Option<crate::app_unregister::AppRegistrationBinding>),
    AppUnregisterOperation(Option<crate::app_unregister::AppUnregisterOperationRecord>),
    LocalIntegrationCleanup(crate::local_integration::LocalCleanupReceipt),
    ManagedFolderSync(crate::managed_sync::ManagedSyncRequestRecord),
    ManagedFolderSyncOperation(Option<crate::managed_sync::ManagedSyncRequestRecord>),
    ManagedFolderSyncs(Vec<crate::managed_sync::ManagedSyncRequestRecord>),
    WindowsUnderlay(crate::underlay::WindowsUnderlayResponse),
    UnderlayProviderIdentity(crate::underlay::UnderlayProviderIdentity),
    VpnDnsServiceStatus(crate::underlay::VpnDnsServiceStatus),
    UnderlayPrepared(crate::underlay::PreparedUnderlay),
    UnderlayStatus(Option<crate::underlay::UnderlayStatus>),
    UnderlayRetiredThrough(u64),
    Pong,
    StreamControlVersion {
        version: u16,
    },
    Identity {
        public_key: String,
        connection_policy: ConnectionPolicy,
    },
    App(AppRecord),
    Resource(ResourceRecord),
    Resources(Vec<ResourceRecord>),
    ResourceAccess(ResourceAccessRecord),
    ConnectionPolicy(ConnectionPolicy),
    People(Vec<AccountRecord>),
    ConnectionRequests(Vec<ConnectionRequestRecord>),
    Device(DeviceRecord),
    Devices(Vec<DeviceRecord>),
    DeviceInvite(DeviceInvite),
    DevicePairingReviews(DevicePairingReviews),
    Group(GroupRecord),
    Groups(Vec<GroupRecord>),
    GroupAccessSnapshot(GroupAccessSnapshot),
    Session(SessionRecord),
    SessionOperation(Option<SessionRecord>),
    IncomingVpnPacketAdmission(Option<crate::vpn_packet_lane::IncomingVpnPacketAdmission>),
    SessionPeer(SessionPeerRecord),
    SessionWriteContext(SessionWriteContext),
    ConnectionMetrics(Vec<ConnectionMetricRecord>),
    VpnHostAvailability(Option<crate::vpn::HostAvailabilityObservation>),
    Tunnel(TunnelRecord),
    LocalForward(LocalForwardRecord),
    PersistentForward(PersistentForwardRecord),
    PersistentForwards(Vec<PersistentForwardRecord>),
    PersistentForwardClosed(PersistentForwardCloseOutcome),
    PersistentForwardOperation(Option<PersistentForwardOperationRecord>),
    ForwardOperation(Option<TransportForwardOperationRecord>),
    PreparedLocalForward(PreparedLocalForward),
    PreparedTunnelPublication(PreparedTunnelPublication),
    Tunnels(Vec<TunnelRecord>),
    Events(Vec<EventRecord>),
    DesktopStatusRevision { revision: u64, owner_revision: u64 },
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
    fn live_folder_requests_keep_flat_strict_wire_and_retirement_identity() {
        use crate::live_folder::*;
        let requests = vec![
            Request::BeginFolderRead(BeginFolderReadRequest {
                export_id: "export-1".into(),
                export_revision: 1,
                session_id: "session-1".into(),
                request_id: 9,
                operation: FolderReadOperation::List {
                    directory: "root".into(),
                    cursor: None,
                },
            }),
            Request::FolderReadOutput(FolderReadOutputRequest {
                ticket: "ticket-1".into(),
                sequence: 1,
                result: FolderReadResult::Failed {
                    code: FolderReadFailure::Unavailable,
                },
            }),
            Request::GetFolderRead(FolderReadTicketRequest {
                ticket: "ticket-1".into(),
            }),
            Request::CloseFolderRead(FolderReadTicketRequest {
                ticket: "ticket-1".into(),
            }),
            Request::RetireFolderReads(RetireFolderReadsRequest {
                export_id: "root-1".into(),
                export_revision: 1,
                session_id: "session-1".into(),
                through_request: 9,
            }),
        ];
        for request in requests {
            let wire = serde_json::to_value(&request).unwrap();
            assert!(wire["operation"].is_string());
            if matches!(&request, Request::BeginFolderRead(_)) {
                assert_eq!(wire["operation"], "begin_folder_read");
                assert_eq!(wire["read_operation"]["kind"], "list");
            }
            assert_eq!(
                serde_json::from_value::<Request>(wire.clone()).unwrap(),
                request
            );
            let mut unknown = wire;
            unknown["local_uri"] = serde_json::json!("content://not-admitted");
            assert!(serde_json::from_value::<Request>(unknown).is_err());
        }
        let response = Response::FolderReadsRetired(FolderReadsRetired {
            export_id: "root-1".into(),
            export_revision: 1,
            session_id: "session-1".into(),
            through_request: 9,
        });
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["result"], "folder_reads_retired");
        assert_eq!(wire["data"]["through_request"], 9);
        assert_eq!(serde_json::from_value::<Response>(wire).unwrap(), response);
    }

    #[test]
    fn persistent_operation_wire_keeps_identity_and_cancel_before_open_distinct() {
        let operation_id = SessionOperationId {
            namespace: "a1".repeat(16),
            sequence: 7,
        };
        let account = "b2".repeat(32);
        let close_wire = serde_json::json!({
            "operation": "close_persistent_tcp_forward_operation",
            "operation_id": {"namespace": operation_id.namespace, "sequence": 7},
            "expected_account": account,
        });
        let close = Request::ClosePersistentTcpForwardOperation {
            operation_id: operation_id.clone(),
            expected_account: account.clone(),
        };
        assert_eq!(serde_json::to_value(&close).unwrap(), close_wire);
        assert_eq!(
            serde_json::from_value::<Request>(close_wire).unwrap(),
            close
        );
        let record = PersistentForwardOperationRecord {
            operation_id: operation_id.clone(),
            account_public_key: account.clone(),
            provider_instance: "original-runtime".into(),
            provider_current: true,
            request: None,
            phase: PersistentForwardOperationPhase::Cancelled,
            forward: None,
            close: None,
            error: None,
        };
        let response = Response::PersistentForwardOperation(Some(record));
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["result"], "persistent_forward_operation");
        assert_eq!(wire["data"]["phase"], "cancelled");
        assert!(wire["data"]["request"].is_null());
        assert!(wire["data"]["forward"].is_null());
        assert!(wire["data"]["close"].is_null());
        assert_eq!(serde_json::from_value::<Response>(wire).unwrap(), response);
        let pending = Response::PersistentForwardOperation(None);
        assert_eq!(
            serde_json::to_value(&pending).unwrap(),
            serde_json::json!({"result":"persistent_forward_operation", "data":null})
        );
    }

    #[test]
    fn persistent_operation_wire_preserves_historical_remote_uncertainty() {
        let record = PersistentForwardOperationRecord {
            operation_id: SessionOperationId {
                namespace: "c3".repeat(16),
                sequence: 11,
            },
            account_public_key: "d4".repeat(32),
            provider_instance: "earlier-runtime".into(),
            provider_current: false,
            request: Some(PersistentForwardOperationRequest {
                target: Target::device("original-peer"),
                tunnel_id: "owned-tcp".into(),
                local_port: 0,
            }),
            phase: PersistentForwardOperationPhase::Interrupted,
            forward: None,
            close: Some(PersistentForwardCloseOutcome {
                forward_id: "original-forward".into(),
                local_closed: true,
                remote_confirmed: false,
                pending_connections: vec![PersistentForwardPendingConnection {
                    forward_id: "child-forward".into(),
                    session_id: "child-session".into(),
                    local_closed: true,
                }],
                untracked_cleanup_connections: 0,
                last_error: None,
            }),
            error: Some("original Provider no longer available".into()),
        };
        let response = Response::PersistentForwardOperation(Some(record));
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(encoded["data"]["provider_current"], false);
        assert_eq!(encoded["data"]["close"]["local_closed"], true);
        assert_eq!(encoded["data"]["close"]["remote_confirmed"], false);
        assert_eq!(
            encoded["data"]["close"],
            serde_json::json!({
                "forward_id": "original-forward", "local_closed": true, "remote_confirmed": false,
                "pending_connections": [{"forward_id":"child-forward", "session_id":"child-session", "local_closed":true}],
                "untracked_cleanup_connections":0, "last_error":null,
            })
        );
        assert_eq!(
            encoded["data"]["close"]["pending_connections"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            serde_json::from_value::<Response>(encoded).unwrap(),
            response
        );
    }

    #[test]
    fn vpn_dns_status_query_round_trip_preserves_provider_policy_binding() {
        let request = Request::GetVpnDnsServiceStatus;
        let request_wire = serde_json::to_value(&request).unwrap();
        assert_eq!(
            request_wire,
            serde_json::json!({"operation": "get_vpn_dns_service_status"})
        );
        assert_eq!(
            serde_json::from_value::<Request>(request_wire).unwrap(),
            request
        );

        let status = crate::underlay::VpnDnsServiceStatus {
            provider_instance_id: "original-provider".into(),
            provider_generation: 7,
            policy_revision: 19,
            capability: Some(crate::vpn::DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: vec!["192.168.44.1".parse().unwrap()],
            }),
            unavailable: None,
        };
        let response = Response::VpnDnsServiceStatus(status.clone());
        let response_wire = serde_json::to_value(&response).unwrap();
        assert_eq!(response_wire["result"], "vpn_dns_service_status");
        assert_eq!(
            response_wire["data"]["provider_instance_id"],
            "original-provider"
        );
        assert_eq!(response_wire["data"]["provider_generation"], 7);
        assert_eq!(response_wire["data"]["policy_revision"], 19);
        assert_eq!(
            serde_json::from_value::<Response>(response_wire).unwrap(),
            response
        );

        let mut status_wire = serde_json::to_value(status).unwrap();
        status_wire["unreviewed_policy"] = serde_json::json!(true);
        assert!(
            serde_json::from_value::<crate::underlay::VpnDnsServiceStatus>(status_wire).is_err()
        );
    }

    #[test]
    fn vpn_dns_unavailable_has_only_constant_wire_and_display_labels() {
        use crate::underlay::{VpnDnsServiceStatus, VpnDnsUnavailable};
        for (reason, label) in [
            (
                VpnDnsUnavailable::DiscoveryUnavailable,
                "discovery_unavailable",
            ),
            (VpnDnsUnavailable::NoUsableUpstream, "no_usable_upstream"),
            (VpnDnsUnavailable::UnsupportedPolicy, "unsupported_policy"),
        ] {
            assert_eq!(reason.to_string(), label);
            assert_eq!(serde_json::to_value(reason).unwrap(), label);
            let status = VpnDnsServiceStatus {
                provider_instance_id: "original-provider".into(),
                provider_generation: 7,
                policy_revision: 19,
                capability: None,
                unavailable: Some(reason),
            };
            let wire = serde_json::to_value(&status).unwrap();
            assert_eq!(wire["unavailable"], label);
            assert_eq!(
                serde_json::from_value::<VpnDnsServiceStatus>(wire).unwrap(),
                status
            );
        }
        assert!(serde_json::from_str::<VpnDnsUnavailable>("\"arbitrary_backend_detail\"").is_err());
    }

    #[test]
    fn session_operation_wire_keeps_discriminator_and_durable_id_distinct() {
        let operation_id = SessionOperationId {
            namespace: "ab".repeat(16),
            sequence: 17,
        };
        let requests = [
            (
                "open_session_idempotent",
                Request::OpenSessionIdempotent {
                    operation: operation_id.clone(),
                    target: Target::AccountDevice {
                        public_key: "cd".repeat(32),
                        device_id: "ef".repeat(32),
                    },
                    protocol: "centeral.file-transfer.v1".into(),
                    transport: SessionTransport::ReliableStream,
                    metadata: BTreeMap::from([("offer".into(), "immutable".into())]),
                },
            ),
            (
                "get_session_operation",
                Request::GetSessionOperation {
                    operation: operation_id.clone(),
                },
            ),
        ];
        for (discriminator, request) in requests {
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire["operation"], discriminator);
            assert_eq!(
                wire["operation_id"],
                serde_json::to_value(&operation_id).unwrap()
            );
            assert_eq!(
                serde_json::from_value::<Request>(wire.clone()).unwrap(),
                request
            );
            let mut missing_id = wire;
            missing_id.as_object_mut().unwrap().remove("operation_id");
            assert!(serde_json::from_value::<Request>(missing_id).is_err());
        }
    }

    #[test]
    fn resource_bundle_wire_requires_group_revision_and_all_reviewed_keys() {
        for operation in ["share_resources_if_current", "unshare_resources_if_current"] {
            let wire = serde_json::json!({
                "operation": operation, "group_id": "group", "expected_group_revision": "opaque-review",
                "resources": [{"resource_id": "files", "expected_public_key": "ab".repeat(32)}]
            });
            let request: Request = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
            let mut no_revision = wire.clone();
            no_revision
                .as_object_mut()
                .unwrap()
                .remove("expected_group_revision");
            assert!(serde_json::from_value::<Request>(no_revision).is_err());
            let mut no_identity = wire;
            no_identity["resources"][0]
                .as_object_mut()
                .unwrap()
                .remove("expected_public_key");
            assert!(serde_json::from_value::<Request>(no_identity).is_err());
        }
    }

    #[test]
    fn conditional_resource_sharing_wire_requires_the_reviewed_identity() {
        for operation in ["share_resource_if_current", "unshare_resource_if_current"] {
            let wire = serde_json::json!({
                "operation": operation, "group_id": "group", "resource_id": "folder",
                "expected_public_key": "ab".repeat(32)
            });
            let request: Request = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
            let mut missing_identity = wire;
            missing_identity
                .as_object_mut()
                .unwrap()
                .remove("expected_public_key");
            assert!(serde_json::from_value::<Request>(missing_identity).is_err());
        }
        for operation in ["share_resource", "unshare_resource"] {
            let wire = serde_json::json!({
                "operation": operation, "group_id": "group", "resource_id": "folder"
            });
            let request: Request = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
        }
    }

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
    fn selected_account_device_has_an_explicit_wire_target() {
        let target = Target::account_device("aa".repeat(32), "bb".repeat(32));
        let value = serde_json::to_value(&target).unwrap();
        assert_eq!(value["type"], "account_device");
        assert_eq!(value["public_key"], "aa".repeat(32));
        assert_eq!(value["device_id"], "bb".repeat(32));
        assert_eq!(serde_json::from_value::<Target>(value).unwrap(), target);
        assert!(
            serde_json::from_value::<Target>(serde_json::json!({
                "type": "account_device", "public_key": "aa".repeat(32)
            }))
            .is_err()
        );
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
        assert!(Target::account_device("peer", "laptop").requires_explicit_permission());
        assert!(
            Target::Account {
                public_key: "peer".into()
            }
            .requires_explicit_permission()
        );
    }

    #[test]
    fn connection_metrics_without_provenance_do_not_infer_locality() {
        let value = serde_json::json!({
            "account_public_key":"owned-account", "device_id":"owned-device", "generation":3,
            "route":"direct", "remote_endpoint":"192.168.1.8:4242",
            "sent_frame_bytes":12, "received_frame_bytes":19, "sent_frames":1,
            "received_frames":2, "connected_elapsed_ms":40
        });
        let record: ConnectionMetricRecord = serde_json::from_value(value.clone()).unwrap();
        assert!(record.selected_local_candidate.is_none());
        assert!(record.transport_socket.is_none());
        assert_eq!(serde_json::to_value(record).unwrap(), value);
    }

    #[test]
    fn connection_metrics_preserve_optional_selection_provenance() {
        let value = serde_json::json!({
            "account_public_key":"owned-account", "device_id":"owned-device", "generation":3,
            "route":"direct", "remote_endpoint":"192.168.1.8:4242",
            "sent_frame_bytes":12, "received_frame_bytes":19, "sent_frames":1,
            "received_frames":2, "connected_elapsed_ms":40,
            "selected_local_candidate":{
                "endpoint":"192.168.1.8:4242", "local_address":"192.168.1.7",
                "netmask":"255.255.255.0", "prefix_len":24, "interface_index":5,
                "revision":7
            }
        });
        let record: ConnectionMetricRecord = serde_json::from_value(value.clone()).unwrap();
        let selected = record.selected_local_candidate.as_ref().unwrap();
        assert_eq!(selected.revision, 7);
        assert_eq!(selected.interface_index, Some(5));
        assert_eq!(record.route, ConnectionRoute::Direct);
        assert_eq!(serde_json::to_value(record).unwrap(), value);
    }

    #[test]
    fn connection_metrics_preserve_socket_bind_without_inferred_locality() {
        for local in ["0.0.0.0:4200", "[::]:4200", "192.168.1.7:4200"] {
            let value = serde_json::json!({
                "account_public_key":"owned-account", "device_id":"owned-device", "generation":3,
                "route":"direct", "remote_endpoint":"192.168.1.8:4242",
                "sent_frame_bytes":12, "received_frame_bytes":19, "sent_frames":1,
                "received_frames":2, "connected_elapsed_ms":40,
                "transport_socket":{
                    "local_endpoint":local, "remote_endpoint":"192.168.1.8:4242", "route_revision":7
                }
            });
            let record: ConnectionMetricRecord = serde_json::from_value(value.clone()).unwrap();
            assert!(record.selected_local_candidate.is_none());
            assert_eq!(
                record.transport_socket.as_ref().unwrap().local_endpoint,
                local
            );
            assert_eq!(serde_json::to_value(record).unwrap(), value);
        }
    }

    #[test]
    fn legacy_tunnel_and_forward_json_keep_raw_defaults() {
        let registration: TunnelRegistration = serde_json::from_value(serde_json::json!({
            "id":"shell", "display_name":"Shell", "transport":"tcp", "host":"127.0.0.1", "port":22
        }))
        .unwrap();
        assert_eq!(registration.control_capability, None);
        let record: TunnelRecord = serde_json::from_value(serde_json::json!({
            "owner_app":"owned.app", "id":"shell", "display_name":"Shell", "transport":"tcp", "host":"127.0.0.1", "port":22, "allowed":[]
        })).unwrap();
        assert_eq!(record.endpoint_protocol, TunnelEndpointProtocol::Raw);
        let request: Request = serde_json::from_value(serde_json::json!({
            "operation":"open_local_tcp_forward", "target":{"type":"device","device_id":"owned-device"}, "tunnel_id":"shell"
        })).unwrap();
        assert!(matches!(
            request,
            Request::OpenLocalTcpForward {
                require_stream_control: false,
                ..
            }
        ));
    }

    #[test]
    fn controlled_registration_debug_keeps_local_capability_redacted() {
        let secret = "c4".repeat(32);
        let request = Request::RegisterTunnel(TunnelRegistration {
            control_capability: Some(
                crate::host_control::ControlCapability::from_hex(&secret).unwrap(),
            ),
            id: "owned-shell".into(),
            display_name: "Shell".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: 12345,
        });
        assert!(!format!("{request:?}").contains(&secret));
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["control_capability"], secret);
        assert_eq!(serde_json::from_value::<Request>(encoded).unwrap(), request);
    }

    #[test]
    fn controlled_forward_local_echo_defaults_off_and_keeps_previous_readers_usable() {
        #[derive(Deserialize)]
        #[serde(tag = "operation", rename_all = "snake_case")]
        enum PreviousRequest {
            PrepareControlledLocalForward { target: Target, tunnel_id: String },
        }
        let previous = serde_json::json!({
            "operation": "prepare_controlled_local_forward",
            "target": { "type": "device", "device_id": "owned-device" },
            "tunnel_id": "owned-shell"
        });
        assert!(matches!(
            serde_json::from_value::<Request>(previous).unwrap(),
            Request::PrepareControlledLocalForward {
                local_echo: false,
                ..
            }
        ));
        for local_echo in [false, true] {
            let request = Request::PrepareControlledLocalForward {
                target: Target::device("owned-device"),
                tunnel_id: "owned-shell".into(),
                local_echo,
            };
            let value = serde_json::to_value(&request).unwrap();
            assert_eq!(
                serde_json::from_value::<Request>(value.clone()).unwrap(),
                request
            );
            let PreviousRequest::PrepareControlledLocalForward { target, tunnel_id } =
                serde_json::from_value(value).unwrap();
            assert_eq!(target, Target::device("owned-device"));
            assert_eq!(tunnel_id, "owned-shell");
        }
    }
}

#[cfg(test)]
mod enrollment_control_v1_codec_tests {
    use super::*;
    #[test]
    fn enrollment_control_v1_distinct_typed_shape_and_explicit_optional_context(){
        let admission=EnrollmentAdmissionV1{account:"a".repeat(64),local_device:"b".repeat(64),
            owner_epoch:"c".repeat(32),provider_instance:"d".repeat(32),app_id:"synthetic.control".into(),
            registration_revision:"review".into(),peer_device:"e".repeat(64),peer_transport_generation:7,
            local_policy_revision:None,role:EnrollmentLocalRoleV1::Initiator};
        let request=Request::EnrollmentControlV1{control:EnrollmentControlRequestV1::PrepareOwner{expected:admission}};
        let mut encoded=serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["operation"],"enrollment_control_v1");
        assert_eq!(encoded["control"]["command"],"prepare_owner");
        assert_eq!(serde_json::from_value::<Request>(encoded.clone()).unwrap(),request);
        encoded["control"]["expected"].as_object_mut().unwrap().remove("local_policy_revision");
        assert!(serde_json::from_value::<Request>(encoded).is_err());
    }
    #[test]
    fn enrollment_lookup_requires_exact_typed_decision(){
        let mut original=EnrollmentAdmissionV1{account:"a".repeat(64),local_device:"b".repeat(64),
            owner_epoch:"c".repeat(32),provider_instance:"d".repeat(32),app_id:"synthetic.control".into(),
            registration_revision:"review".into(),peer_device:"e".repeat(64),peer_transport_generation:7,
            local_policy_revision:None,role:EnrollmentLocalRoleV1::Initiator};
        let operation=SessionOperationId{namespace:"01".repeat(16),sequence:1};
        let direction=EnrollmentDirectionV1::InitiatorSends;
        let offer=EnrollmentControlRequestV1::LookupOperation{original:original.clone(),operation:operation.clone(),direction};
        original.role=EnrollmentLocalRoleV1::Responder;
        let proposal=EnrollmentProposalV1{id:"f".repeat(32),app_id:original.app_id.clone(),
            initiator_device:original.peer_device.clone(),responder_device:original.local_device.clone(),operation,direction};
        let review=EnrollmentControlRequestV1::LookupReview{original,proposal};
        for (control,tag,field) in [(offer,"lookup_operation","direction"),(review,"lookup_review","proposal")]{
            let request=Request::EnrollmentControlV1{control};
            let mut encoded=serde_json::to_value(&request).unwrap();
            assert_eq!(encoded["control"]["command"],tag);
            assert_eq!(serde_json::from_value::<Request>(encoded.clone()).unwrap(),request);
            encoded["control"].as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Request>(encoded).is_err());
        }
    }
    #[test]
    fn enrollment_dormant_retirement_receipt_has_no_live_transport_context(){
        let receipt=EnrollmentDormantRetirementV1{
            account:"a".repeat(64),owner_epoch:"b".repeat(32),original_provider_instance:"c".repeat(32),
            registration_revision:"review".into(),original_local_policy_revision:None,
            proposal:EnrollmentProposalV1{id:"d".repeat(32),app_id:"synthetic.control".into(),
                initiator_device:"e".repeat(64),responder_device:"f".repeat(64),
                operation:SessionOperationId{namespace:"01".repeat(16),sequence:1},
                direction:EnrollmentDirectionV1::InitiatorSends},
            local_review_revision:"02".repeat(16),peer_review_revision:None,observed_phase:EnrollmentReviewPhaseV1::Offered};
        let mut encoded=serde_json::to_value(&receipt).unwrap();
        assert!(encoded.get("peer_transport_generation").is_none());
        assert!(encoded.get("admission").is_none());
        assert!(serde_json::from_value::<EnrollmentReceiptV1>(encoded.clone()).is_err());
        assert_eq!(serde_json::from_value::<EnrollmentDormantRetirementV1>(encoded.clone()).unwrap(),receipt);
        encoded.as_object_mut().unwrap().remove("original_local_policy_revision");
        assert!(serde_json::from_value::<EnrollmentDormantRetirementV1>(encoded).is_err());
    }
}

#[cfg(test)]
mod resource_inventory_status_codec_tests {
    use super::*;

    #[test]
    fn old_metrics_remain_unknown_and_each_new_status_has_exact_wire_tag() {
        let legacy = serde_json::json!({"account_public_key":"a".repeat(64),
            "device_id":"b".repeat(64),"generation":7,"route":"direct",
            "remote_endpoint":null,"sent_frame_bytes":0,"received_frame_bytes":0,
            "sent_frames":0,"received_frames":0,"connected_elapsed_ms":10});
        let row: ConnectionMetricRecord = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(row.resource_inventory_status, None);
        assert_eq!(serde_json::to_value(&row).unwrap(), legacy);
        for (status, tag) in [(ResourceInventoryStatus::WaitingHello,"waiting_hello"),
            (ResourceInventoryStatus::Incompatible,"incompatible"),
            (ResourceInventoryStatus::Reconciling,"reconciling"),
            (ResourceInventoryStatus::Current,"current"),
            (ResourceInventoryStatus::RetryWaiting,"retry_waiting"),
            (ResourceInventoryStatus::Deferred,"deferred")] {
            let mut exact = legacy.clone();
            exact["resource_inventory_status"] = tag.into();
            let decoded: ConnectionMetricRecord = serde_json::from_value(exact.clone()).unwrap();
            assert_eq!(decoded.resource_inventory_status, Some(status));
            assert_eq!(serde_json::to_value(decoded).unwrap(), exact);
        }
        let mut malformed=legacy;
        malformed["resource_inventory_status"]="synced".into();
        assert!(serde_json::from_value::<ConnectionMetricRecord>(malformed).is_err());
    }
}
